//!   tick `after-free`  every [`LOOK_S`] seconds: each held row all of whose items have ENDED is stamped `after_freed`, and the
//!   starter is woken for the row's owner at once (event `task.freed`), its own clock left as it is.
//!
//! A WRITE THAT LIFTS A HOLD ([`lifted_by`]: a row ends, a `BLOCKED:` is taken back, a wait is removed) posts [`LIFTED`]
//! through `Record::publish`, and this tick runs a second on ([`super::GATHER`], so a burst is one run) without waiting for
//! `LOOK_S`; the owner of a row whose own block went is woken with a `task.freed`.
//!
//! A ROW THAT BECOMES READY ([`ready_for`]: filed, handed over or reopened with its whole brief, or its brief completed)
//! wakes the starter for its owner too ([`READY`]), so it does not stand until the starter's next look, up to 5 minutes on.
//!
//! The same tick ends a `BLOCKED:` that has had its answer or its time ([`super::blockend`]).
//!
//! The row keeps `after_freed` and, from its first lane claim, helper or claim after that, `after_begun`: `fleet q lane-fill`
//! says from the two how long freed work waits ([`freed_line`]).
//!
//! ENDED: the row is closed (or done, archived, abandoned), or its close is proposed with a commit cited (the close door proved
//! it). A comment that says so ends nothing. A `live:` commit has ended when the live release holds it, the reading
//! `liveseen` takes. A blocker nobody can read has not ended.

use fleetd_chat::whereheis::{Reading, Where};
use super::offer::RowMap;
use super::{mount_row_watch_on, row_ended, tell_once, Rows, Tell};
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:after-free";
/// Seconds between two looks: a write that lifts a hold wakes the tick at once, so this only bounds `live:` and `at:` items.
const LOOK_S: f64 = 60.0;
const PAST_S: f64 = 3600.0;
/// The event a stamp posts, its data the row's owner as `seat`.
pub const FREED: &str = "task.freed";

/// The event of a task write that lifts a hold, its data the seat to wake ("" where only this tick has to look).
pub(crate) const LIFTED: &str = "task.lifted";

/// The event of a task write that makes a row ready to start, its data the row's owner as `seat`. It goes to the starter
/// alone: nothing was held, so there is no wait to end and nobody to tell.
pub(crate) const READY: &str = "task.ready";

/// The owner to wake when writing `next` over `prev` gives that seat a row with a whole brief it did not hold before. It
/// reads the brief without the starter's rule about who wrote it: a woken look judges the row again.
pub(crate) fn ready_for(prev: Option<&Map<String, Value>>, next: &Map<String, Value>) -> Option<String> {
    let owner = |row: &Map<String, Value>| row.get("owner").and_then(Value::as_str).unwrap_or("").to_owned();
    let briefed = |row: &Map<String, Value>| !ended(row) && crate::brief::inspect(row).complete();
    let to = owner(next);
    let held = prev.is_some_and(|prev| owner(prev) == to && briefed(prev));
    (!to.is_empty() && !held && briefed(next)).then_some(to)
}

/// The seat to name in [`LIFTED`] when writing `next` over `prev` lifts a hold, else None. It reads wider than the block
/// reader does (any `UNBLOCKED:` line counts): a woken look reads the row again and decides.
pub(crate) fn lifted_by(prev: &Map<String, Value>, next: &Map<String, Value>) -> Option<String> {
    use fleetd_bones::row_block::{active_block, after_wait, unblocks};
    if ended(next) {
        return (!ended(prev)).then(String::new);
    }
    let block = |row| active_block(row, &[], |_| true);
    let comments = |row: &Map<String, Value>| row.get("comments").and_then(Value::as_array).and_then(|c| c.last().cloned());
    let said = comments(next).filter(|c| comments(prev).as_ref() != Some(c) && unblocks(c)).is_some();
    let gone = block(prev).is_some() && block(next).is_none();
    // The free stamp ends a wait too, and this tick wrote it.
    let unwaited = after_wait(prev).is_some() && after_wait(next).is_none() && next.get("after_freed").is_none_or(Value::is_null);
    (said || gone || unwaited).then(|| next.get("owner").and_then(Value::as_str).unwrap_or("").to_owned())
}

/// Stamps only the revision that was read free, returning false if it moved; the last word is what ended the wait where that was no blocker's end.
pub type Free = Arc<dyn Fn(&str, u64, f64, Option<&str>) -> Result<bool, String> + Send + Sync>;

/// Writes the one comment that ends a row's block ([`super::blockend`]): the row, the revision it was read at, the words, the
/// instant. False: the row moved since.
pub type EndBlock = Arc<dyn Fn(&str, u64, &str, f64) -> Result<bool, String> + Send + Sync>;

pub struct Binds {
    pub rows: Rows,
    pub free: Free,
    pub end_block: EndBlock,
    /// Says a [`TELL_HIM`] row's word (the word, the row) on the owner's phone; false where no way to it took the word.
    pub phone: Arc<dyn Fn(&str, &str) -> bool + Send + Sync>,
    pub tell: Tell,
    pub state_root: Option<PathBuf>,
    pub chat_dir: PathBuf,
}

pub const TELL_HIM: &str = "Tell him: ";

/// What `row` tells the owner once its `--after` has ended, None for any other row.
pub(crate) fn his_word(row: &Map<String, Value>) -> Option<&str> {
    let word = row.get("title").and_then(Value::as_str)?.strip_prefix(TELL_HIM)?.trim();
    (!word.is_empty() && !items_of(row).is_empty()).then_some(word)
}

/// The items `row` waits for, as written.
pub(crate) fn items_of(row: &Map<String, Value>) -> Vec<&str> {
    row.get("after").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

pub(crate) fn clear_wait(row: &mut Map<String, Value>) {
    for key in ["after", "after_freed", "after_begun", "after_repo"] {
        row.remove(key);
    }
}

/// Drops every `live:SHA` wait item named in `why` (a taken-out-of-main free) from `row`.
pub(crate) fn drop_taken_out_live(row: &mut Map<String, Value>, items: &[&str], why: &str) {
    let kept: Vec<&str> = items
        .iter()
        .copied()
        .filter(|item| !(item.starts_with("live:") && names_live_item(why, item)))
        .collect();
    if kept.len() == items.len() {
        return;
    }
    if kept.is_empty() {
        row.remove("after");
        row.remove("after_repo");
    } else {
        row.insert("after".into(), Value::from(kept.clone()));
        if !kept.iter().any(|item| item.starts_with("live:")) {
            row.remove("after_repo");
        }
    }
}

fn names_live_item(why: &str, item: &str) -> bool {
    let bytes = why.as_bytes();
    let mut start = 0;
    while let Some(pos) = why[start..].find(item) {
        let at = start + pos;
        let before_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let end = at + item.len();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = at + 1;
    }
    false
}

/// Whether the blocker `row` has ended (module doc).
pub(crate) fn ended(row: &Map<String, Value>) -> bool {
    ended_in(row, None)
}

fn ended_in(row: &Map<String, Value>, global: Option<&Path>) -> bool {
    if row_ended(row) {
        return true;
    }
    crate::close_proposal::proposal_stands(row, crate::clock::now(), global)
        && row.get("close_proposal").and_then(|p| p.get("reason")).and_then(Value::as_str).is_some_and(|reason| {
            let reason = reason.trim_start();
            !reason.starts_with("met-by ") && !reason.starts_with("measured ") && crate::text::commit_cited(reason)
        })
}

/// An `at:STAMP` item's instant, epoch seconds, when `STAMP` is one stamp this reads ([`crate::clock::parse_stamp`]).
pub(crate) fn at_instant(item: &str) -> Option<f64> {
    crate::clock::parse_stamp(item.strip_prefix("at:")?)
}

pub(crate) const HIS_CALL: &str = "his:call";

pub(crate) const HIS_BACK: &str = "his:back";
pub(crate) const HIS_COMPUTER: &str = "his:computer";

/// Whether `item`, one of the two above, has ended with him at `place`.
fn he_is_there(item: &str, place: Where) -> bool {
    place == Where::Computer || (item == HIS_BACK && place == Where::Phone)
}

/// The newest voice-call sheet of `state_root` that began at or after `stamp` (epoch seconds): its file name and the
/// instant it began. A sheet of a test or a play never lands in the live folder (it runs on a server of its own state
/// root), so every sheet here is a call of his; a name that is not a call sheet (`heard.jsonl`, `*.told`, `tone/`) is
/// skipped. The name is the sheet's own (`<start_ms>.json` or `<start_ms>-dm.json`), never its content.
fn call_after(state_root: &Path, stamp: f64) -> Option<(String, f64)> {
    let dir = state_root.join("voice-calls");
    let Ok(entries) = std::fs::read_dir(&dir) else { return None };
    let mut best: Option<(String, f64)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !name.ends_with(".json") || name.contains("heard") || name.contains("tone") {
            continue;
        }
        // A sheet's name is its start in milliseconds (zero-padded epoch ms), except a lane call's `-dm` suffix.
        let stem = name.trim_end_matches(".json");
        let start_ms: u64 = stem.trim_end_matches("-dm").parse().unwrap_or(u64::MAX);
        if (start_ms as f64 / 1000.0) < stamp {
            continue;
        }
        if best.as_ref().is_none_or(|(_, at)| (start_ms as f64 / 1000.0) > *at) {
            best = Some((name.to_owned(), start_ms as f64 / 1000.0));
        }
    }
    best
}

/// How `item` of a waiting row reads now, for `fab task show`.
pub(crate) fn state_of(item: &str, repo: &str, row_of: &dyn Fn(&str) -> Option<Map<String, Value>>, he: &dyn Fn() -> Reading) -> String {
    if item == HIS_BACK || item == HIS_COMPUTER {
        let read = he();
        if he_is_there(item, read.place) {
            return "ended".into();
        }
        let until = if item == HIS_BACK { "back" } else { "at his computer" };
        let now = match read.place {
            Where::Gone => "gone",
            Where::Phone => "on the phone",
            _ => "unknown",
        };
        return format!("waits until he is {until} ({now}: {})", read.why);
    }
    if let Some(sha) = item.strip_prefix("live:") {
        let repo = Path::new(repo);
        let tip = crate::commitproof::trunk_tip(repo);
        let out = tip.as_deref().is_some_and(|tip| crate::commitproof::taken_out(repo, sha, tip) == Some(true));
        let unread = tip.as_deref().is_some_and(|tip| crate::commitproof::taken_out(repo, sha, tip).is_none());
        return if out { "taken out of main".into() } else if unread { "its taken-out reading could not be made".into() } else { "not live yet".into() };
    }
    if let Some(stamp) = item.strip_prefix(&format!("{HIS_CALL}:")) {
        return match stamp.parse::<f64>() {
            Ok(s) => format!("waits for the owner's call (held since {})", crate::clock::iso(s)),
            Err(_) => "waits for the owner's call".to_owned(),
        };
    }
    if let Some(at) = at_instant(item) {
        return if crate::clock::now() >= at { "ended".into() } else { format!("waits until {}", crate::clock::iso(at)) };
    }
    match row_of(item) {
        None => "unknown".into(),
        Some(row) if ended(&row) => "ended".into(),
        Some(row) => ["state", "status"].iter().find_map(|k| row.get(*k).and_then(Value::as_str)).unwrap_or("open").to_owned(),
    }
}

/// Row `id` as a task verb reads it: the native record's or the routed union's, by `legacy::pick`.
pub(crate) fn row_in(record: &crate::record::Record, union: Option<&crate::union::Rows>, id: &str) -> Option<Map<String, Value>> {
    let (native, routed) = (record.get(id), union.and_then(|u| u.get(id)));
    match crate::legacy::pick(native, routed) {
        crate::legacy::Home::Native => native.cloned(),
        crate::legacy::Home::Legacy => routed.cloned(),
        crate::legacy::Home::Absent => None,
    }
}

/// `sha` as the checkout at `cwd` reads it: (the full commit, the repository that holds it).
pub(crate) fn full_sha(cwd: Option<&str>, sha: &str) -> Option<(String, String)> {
    let cwd = Path::new(cwd?);
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    let commit = format!("{sha}^{{commit}}");
    let full = git.run(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", &commit]);
    let dir = git.run(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    (full.ok() && dir.ok()).then(|| (full.out.trim().to_owned(), dir.out.trim().to_owned()))
}

fn live_home(global: &Path) -> Option<PathBuf> {
    let estate = fleetd_seats::duty::live_estate_root(global)?;
    let live = fleetd_seats::duty::live_release_commit(global)?;
    let dir = estate.join("releases").join(live);
    fleetd_seats::oldcopy::home_repo(Some(&dir)).map(PathBuf::from)
}

/// The asked words as the row stores them, or why not. `me` is the row being changed (None for a new one), `row_of` reads
/// any row, `own` resolves a commit in the caller's checkout to (full sha, that repository), `global` is the front's
/// root, whose settings say which estate the live version of fleet is read from, and `cwd` is the folder this was asked
/// from (the name the refusal gives when no checkout knows the commit).
/// Returns the items and the repository the `live:` ones are read in.
pub(crate) fn asked(
    me: Option<&str>,
    words: &[&str],
    row_of: &dyn Fn(&str) -> Option<Map<String, Value>>,
    own: &dyn Fn(&str) -> Option<(String, String)>,
    global: &Path,
    cwd: Option<&str>,
) -> Result<(Vec<String>, Option<String>), String> {
    let (mut items, mut repo) = (Vec::new(), None);
    let mut unknown = Vec::new();
    for word in words.iter().map(|w| w.trim()) {
        let item = if let Some(stamp) = word.strip_prefix("at:") {
            let at = crate::clock::parse_stamp(stamp)
                .ok_or_else(|| format!("--after {word}: want a stamp this reads, as 2026-12-27T09:00 or 2026-12-27"))?;
            let now = crate::clock::now();
            if at < now - PAST_S {
                let mut ahead = crate::clock::year_ahead(at);
                // The year ahead is named as the call that WORKS: a stamp years past stays past until the years
                // catch up, so the years go on until the named moment is no longer more than an hour past.
                while ahead < now - PAST_S {
                    ahead = crate::clock::year_ahead(ahead);
                }
                return Err(format!(
                    "--after {word} is already past ({}): the same day and hour in the year ahead is --after at:{}, as the call that works",
                    crate::clock::iso(at),
                    crate::clock::iso(ahead)
                ));
            }
            format!("at:{}", crate::clock::iso(at))
        } else if word == HIS_BACK || word == HIS_COMPUTER {
            word.to_owned()
        } else if word == HIS_CALL {
            format!("{HIS_CALL}:{}", crate::clock::now())
        } else if let Some(sha) = word.strip_prefix("live:") {
            let live = live_home(global);
            let asked_from = cwd.unwrap_or("the folder this was asked from");
            let live_named = live.as_ref().map_or_else(|| "no checkout".to_owned(), |h| h.to_string_lossy().into_owned());
            let at_live = live.as_ref().and_then(|home| full_sha(Some(&home.to_string_lossy()), sha));
            match own(sha).or(at_live) {
                Some((full, at)) => {
                    if repo.as_ref().is_some_and(|previous| previous != &at) {
                        return Err("--after live: commits must share one repository; use separate rows for different repositories".to_owned());
                    }
                    repo = Some(at);
                    format!("live:{full}")
                }
                None => {
                    return Err(format!("--after {word}: no such commit in {asked_from}, nor in {live_named} (the checkout the live version of fleet is read from); run this from a checkout of the repository that holds the commit"));
                }
            }
        } else if crate::verbs::full_task_id(word) {
            if Some(word) == me {
                return Err(format!("--after {word}: a row cannot wait for itself"));
            }
            if row_of(word).is_none() {
                unknown.push(word.to_owned());
            }
            word.to_owned()
        } else {
            return Err(format!("--after {word}: want a full row id (task/N), live:SHA, at:STAMP, his:call, his:back or his:computer"));
        };
        if !items.contains(&item) {
            items.push(item);
        }
    }
    if !unknown.is_empty() {
        return Err(format!("--after names no such row: {}", unknown.join(", ")));
    }
    if let Some(me) = me {
        let (mut seen, mut walk) = (BTreeSet::new(), items.iter().map(|i| vec![i.clone()]).collect::<Vec<_>>());
        while let Some(path) = walk.pop() {
            let at = path.last().cloned().unwrap_or_default();
            if at == me {
                return Err(format!("--after would close a circle: {me} waits for {}", path.join(" waits for ")));
            }
            if !seen.insert(at.clone()) {
                continue;
            }
            let Some(row) = row_of(&at).filter(|r| !ended(r) && r.get("after_freed").is_none_or(Value::is_null)) else { continue };
            for next in items_of(&row) {
                let mut longer = path.clone();
                longer.push(next.to_owned());
                walk.push(longer);
            }
        }
    }
    Ok((items, repo))
}

/// Whether `row` is held by what it waits for: the one block reader ([`fleetd_bones::row_block::after_wait`]), read where the resident reads it.
pub fn waiting(row: &Map<String, Value>) -> bool {
    fleetd_bones::row_block::after_wait(row).is_some()
}

/// The open rows that wait and whose items have all ended; `is_live` answers for a `live:` commit of a repository.
#[cfg(test)]
fn freeable(rows: &RowMap, now: f64, is_live: &dyn Fn(&str, &str) -> bool) -> Vec<String> {
    freeable_in(rows, now, is_live, None, None, None)
}

fn freeable_in(rows: &RowMap, now: f64, is_live: &dyn Fn(&str, &str) -> bool, global: Option<&Path>, state_root: Option<&Path>, he: Option<&dyn Fn() -> Where>) -> Vec<String> {
    let mut out = Vec::new();
    let place = std::cell::OnceCell::new();
    let calls = state_root.filter(|_| rows.values().any(|row| items_of(row).iter().any(|item| item.starts_with(&format!("{HIS_CALL}:")))));
    for (id, row) in rows {
        let items = items_of(row);
        if items.is_empty() || row_ended(row) || row.get("after_freed").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let repo = row.get("after_repo").and_then(Value::as_str).unwrap_or("");
        let done = items.iter().all(|item| match item.strip_prefix("live:") {
            Some(sha) => !repo.is_empty() && is_live(repo, sha),
            // An `at:STAMP` item has ended when its moment has come: the hold ends by itself.
            None if item.starts_with("at:") => at_instant(item).is_some_and(|at| now >= at),
            None if item.starts_with(&format!("{HIS_CALL}:")) => {
                item[HIS_CALL.len() + 1..].parse::<f64>().ok().is_some_and(|stamp| {
                    calls.is_some_and(|root| call_after(root, stamp).is_some())
                })
            }
            None if *item == HIS_BACK || *item == HIS_COMPUTER => he.is_some_and(|read| he_is_there(item, *place.get_or_init(read))),
            None => rows.get(*item).is_some_and(|b| ended_in(b, global)),
        });
        if done {
            out.push(id.clone());
        }
    }
    out
}

pub(crate) fn freed_call(row: &Map<String, Value>, state_root: Option<&Path>) -> Option<(String, f64)> {
    let root = state_root?;
    items_of(row).iter().find_map(|item| item.strip_prefix(&format!("{HIS_CALL}:")))
        .and_then(|stamp| stamp.parse::<f64>().ok())
        .and_then(|stamp| call_after(root, stamp))
}

/// What a `--waits-for` text names that a program can check: each `task/N` (`task/A to task/B` names every one between)
/// and each commit after `live:` or "waits for live". None: it names none, names a row in a form not read whole here
/// (`task/5, 7`, `task/5..9`, another ledger's id), or names a bare commit SHA, a time/duration/date, or a compound
/// condition (`and`/`plus` something other than a `task/N` or `live:SHA`), and then the text holds as it did.
fn named_in(text: &str) -> Option<Vec<String>> {
    static RE: std::sync::OnceLock<[fleetd_infra::regex::Regex; 8]> = std::sync::OnceLock::new();
    let [range, unread, row, live, bare_sha, timed, compound, item_head] = RE.get_or_init(|| {
        [
            r"\btask/(\d+)\s+(?:to|through)\s+task/(\d+)",
            r"\btask/\d+\s*(?:\.\.+|-|–|—|to|through|and|or|,|/|\+|&)\s*#?\d|\b[a-z][a-z0-9_-]*/\d+",
            r"\btask/(\d+)",
            r"(?i)(?:\blive:|\bwaits? for live:?\s+)([0-9a-f]{7,40})\b",
            r"(?i)\b[0-9a-f]{7,40}\b",
            r"(?i)\b(?:\d+\s*(?:h|hr|hrs|hours?|d|days?|m|mins?|minutes?)|hours?|days?|minutes?|weeks?|am|pm|pt|utc|tomorrow|tonight|monday|tuesday|wednesday|thursday|friday|saturday|sunday|\d{1,2}:\d{2}|\d{2}-\d{2})\b",
            r"(?i)\b(?:and|plus)\s+(\S+)",
            r"^(?:task/\d+|live:[0-9a-f]{7,40})\b",
        ]
        .map(|p| fleetd_infra::regex::python(p).expect("static wait regex"))
    });
    let number = |c: &fleetd_infra::regex::Captures<'_>, n: usize| c.get(n).and_then(|m| m.as_str().parse::<u64>().ok());
    let mut items = BTreeSet::new();
    for c in range.captures_iter(text) {
        let (a, b) = (number(&c, 1)?, number(&c, 2)?);
        if b < a || b - a > 100 {
            return None;
        }
        items.extend((a..=b).map(|n| format!("task/{n}")));
    }
    let rest = range.replace_all(text, " ");
    if unread.find_iter(&rest).any(|m| !m.as_str().starts_with("task/") || !m.as_str()[5..].chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let no_live = live.replace_all(&rest, " ");
    let is_sha = |s: &str| {
        s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().any(|b| matches!(b.to_ascii_lowercase(), b'a'..=b'f'))
    };
    if bare_sha.find_iter(&no_live).any(|m| is_sha(m.as_str())) || timed.is_match(&no_live) {
        return None;
    }
    if compound.captures_iter(text).any(|c| !item_head.is_match(&c[1].to_ascii_lowercase())) {
        return None;
    }
    items.extend(row.captures_iter(&rest).filter_map(|c| number(&c, 1)).map(|n| format!("task/{n}")));
    items.extend(live.captures_iter(&rest).map(|c| format!("live:{}", c[1].to_ascii_lowercase())));
    (!items.is_empty()).then(|| items.into_iter().collect())
}

/// The open rows a `--waits-for` text still holds ([`super::offer::waits_until_ahead`]) whose every named event has
/// happened, by the same reading of "ended" as `--after`. A commit is looked for in each checkout any row names.
fn waits_over(rows: &RowMap, now: f64, is_live: &dyn Fn(&str, &str) -> bool, global: Option<&Path>) -> Vec<String> {
    let repo = |row: &Map<String, Value>| {
        let observed = row.get("observed").and_then(|o| o.pointer("/commit/repo"));
        row.get("after_repo").or(observed).and_then(Value::as_str).map(str::to_owned)
    };
    let repos = std::cell::OnceCell::new();
    let held = |sha: &str| repos.get_or_init(|| rows.values().filter_map(|r| repo(r)).collect::<BTreeSet<_>>()).iter().any(|r| is_live(r, sha));
    let over = |row: &Map<String, Value>| {
        let text = row.get("waits_for").and_then(Value::as_str).unwrap_or("");
        !row_ended(row)
            && fleetd_bones::row_block::after_wait(row).is_none()
            && super::offer::waits_until_ahead(row, now).is_some()
            && named_in(text).is_some_and(|items| {
                items.iter().all(|item| match item.strip_prefix("live:") {
                    Some(sha) => held(sha),
                    None => rows.get(item).is_some_and(|b| ended_in(b, global)),
                })
            })
    };
    rows.iter().filter(|(_, row)| over(row)).map(|(id, _)| id.clone()).collect()
}

/// Whether the live release holds `sha` of `repo`, and the fabd beside the front too where the change is its own; a commit git cannot read is never called live.
pub(crate) fn is_live(global: &Path, repo: &str, sha: &str) -> bool {
    let Some(live) = fleetd_seats::duty::live_release_commit(global) else { return false };
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, &live, || {
        let ran = git.run(Path::new(repo), &["merge-base", "--is-ancestor", sha, &live]);
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(ran.err),
        }
    })
    .unwrap_or(false)
        && fleetd_seats::duty::fabd_follows(global, Path::new(repo), sha).is_none()
}

/// Whether the landing that brought each waiting row's `live:` commit was taken out of main, by repository and
/// commit. The kept out-set is the keep: each ask reads the set built for `(repo, trunk tip)` once, so a look asks
/// git only when main has moved or the set is new. `None` — a release whose set could not be built — is no answer
/// that the commit stands, so the caller holds the row instead of telling it the change went live.
fn out_of_main(rows: &RowMap) -> HashMap<(String, String), Option<bool>> {
    let mut asked = BTreeSet::new();
    for row in rows.values().filter(|r| !row_ended(r) && waiting(r)) {
        let Some(repo) = row.get("after_repo").and_then(Value::as_str).filter(|r| !r.is_empty()) else { continue };
        asked.extend(items_of(row).iter().filter_map(|i| i.strip_prefix("live:")).map(|sha| (repo.to_owned(), sha.to_owned())));
    }
    let mut tips: HashMap<String, Option<String>> = HashMap::new();
    let mut answers: HashMap<(String, String), Option<bool>> = HashMap::new();
    asked.retain(|key| {
        let repo = Path::new(&key.0);
        let Some(tip) = tips.entry(key.0.clone()).or_insert_with(|| crate::commitproof::trunk_tip(repo)).clone() else { return false };
        answers.insert(key.clone(), crate::commitproof::taken_out(repo, &key.1, &tip));
        true
    });
    answers
}

/// Writes on a freed `row` that somebody began it, once; false where there is nothing to write.
pub(crate) fn begin(row: &mut Map<String, Value>, now: f64) -> bool {
    let owed = row.get("after_freed").is_some_and(|v| !v.is_null()) && row.get("after_begun").is_none_or(Value::is_null);
    if owed {
        row.insert("after_begun".into(), Value::from(now));
    }
    owed
}

/// The one line of `fleet q lane-fill` on freed work, from the rows' own stamps. `because` says why an open freed row nobody
/// began still waits. A row that ended with no start stamp is UNKNOWN, neither begun nor waiting.
pub(crate) fn freed_line(rows: &RowMap, now: f64, because: &dyn Fn(&str, &Map<String, Value>) -> String) -> String {
    let at = |row: &Map<String, Value>, key: &str| row.get(key).and_then(Value::as_f64);
    let (mut freed, mut begun, mut unknown) = (0u64, 0u64, 0u64);
    let mut longest: Option<(f64, &str, &Map<String, Value>)> = None;
    for (id, row) in rows {
        let Some(free) = at(row, "after_freed") else { continue };
        let started = at(row, "after_begun");
        let ended = row_ended(row);
        if now - free <= 86_400.0 {
            freed += 1;
            begun += u64::from(started.is_some_and(|s| s - free <= 3600.0));
            unknown += u64::from(started.is_none() && ended);
        }
        if started.is_none() && !ended && longest.is_none_or(|(waited, ..)| now - free > waited) {
            longest = Some((now - free, id, row));
        }
    }
    let mut out = format!("freed work: {freed} freed in 24 h");
    if freed > 0 {
        let known = freed - unknown;
        let percent = (begun * 100 + known / 2).checked_div(known).map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string());
        out.push_str(&format!(", {begun} begun within an hour ({percent} percent)"));
        if unknown > 0 {
            out.push_str(&format!(", {unknown} UNKNOWN (ended with no start stamp)"));
        }
    }
    match longest {
        None => out.push_str(", longest wait now: none"),
        Some((waited, id, row)) => {
            let minutes = (waited.max(0.0) / 60.0) as u64;
            out.push_str(&format!(", longest wait now: {id} {}:{:02}, because {}", minutes / 60, minutes % 60, because(id, row)));
        }
    }
    out
}

/// Mount the tick.
pub fn mount(bones: &Bones, global: &Path, binds: Binds) -> Result<(), String> {
    let global = global.to_path_buf();
    let Binds { rows, free, end_block, phone, tell, state_root, chat_dir } = binds;
    let he = fleetd_chat::store::resolve_chat_store(&global, Some((&chat_dir, state_root.as_deref().unwrap_or(&global))));
    let poster = bones.poster();
    mount_row_watch_on(
        bones,
        TICK,
        Some(LIFTED),
        "each open task row that waits for rows or live commits is stamped free once all of them have ended, and a BLOCKED whose answer has come or whose bound is over is ended with one comment, so the starter takes it at its next look",
        LOOK_S,
        move |_root, now, told, woken| {
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (LOOK_S, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let live = |repo: &str, sha: &str| is_live(&global, repo, sha);
            let out = out_of_main(&rows);
            let gone = |repo: &str, sha: &str| out.get(&(repo.to_owned(), sha.to_owned())) == Some(&Some(true));
            let standing = |repo: &str, sha: &str| out.get(&(repo.to_owned(), sha.to_owned())) == Some(&Some(false));
            let mut due = freeable_in(&rows, now, &|repo, sha| gone(repo, sha) || (standing(repo, sha) && live(repo, sha)), Some(&global), state_root.as_deref(), Some(&|| fleetd_chat::whereheis::read(&he, now as i64).place));
            // All commits a row waited for that were taken out of main, and the words that say so.
            let undone = |id: &str| {
                let row = rows.get(id).filter(|r| waiting(r))?;
                let repo = row.get("after_repo").and_then(Value::as_str)?;
                let shas: Vec<&str> = items_of(row)
                    .into_iter()
                    .filter_map(|i| i.strip_prefix("live:"))
                    .filter(|sha| gone(repo, sha))
                    .collect();
                if shas.is_empty() {
                    return None;
                }
                let items: Vec<String> = shas.iter().map(|sha| format!("live:{sha}")).collect();
                let why = if items.len() == 1 {
                    format!("{} was taken out of main, so it is not live; land the change again and wait for the new commit", items[0])
                } else {
                    format!("{} were taken out of main, so they are not live; land the change again and wait for the new commit", items.join(", "))
                };
                Some((shas.join("+"), why))
            };
            let over = waits_over(&rows, now, &live, Some(&global));
            due.extend(over.into_iter().filter(|id| !due.contains(id)).collect::<Vec<_>>());
            let mut failed = Vec::new();
            // A replacement wait belongs to the next look. Neither wake nor tell for the obsolete one.
            due.retain(|id| {
                let row = &rows[id];
                let Some(rev) = row.get("rev").and_then(Value::as_u64) else {
                    failed.push(format!("{id}: no row revision to free"));
                    return false;
                };
                match free(id, rev, now, undone(id).as_ref().map(|(_, why)| why.as_str())) {
                    Ok(false) => return false,
                    Err(why) => {
                        failed.push(format!("{id}: {why}"));
                        return false;
                    }
                    Ok(true) => {}
                }
                let owner = row.get("owner").and_then(Value::as_str).unwrap_or("");
                if let Err(why) = poster.post(FREED, id, serde_json::json!({"seat": owner})) {
                    failed.push(format!("{id}: {why}"));
                }
                true
            });
            let wake = |seat: &String| poster.post(FREED, seat, serde_json::json!({"seat": seat})).err();
            failed.extend(woken.iter().filter(|seat| !seat.is_empty()).filter_map(wake));
            let fyi_failed: Vec<String> = due.iter().filter_map(|id| {
                let owner = rows.get(id).and_then(|row| row.get("owner")).and_then(Value::as_str).unwrap_or("");
                // Freed by a commit that went out of main, it has not happened: its owner hears that, he hears nothing.
                let him = rows.get(id).filter(|row| row.get("after_freed").is_none_or(Value::is_null)).and_then(|row| his_word(row)).filter(|_| undone(id).is_none());
                if let Some(word) = him {
                    if phone(word, id) {
                        return None;
                    }
                    let text = format!("[ACT] {id} has happened and his phone could not be reached; tell him yourself: {word}");
                    return match owner {
                        "" => Some(format!("{id}: his phone could not be reached, and the row has no owner to tell him")),
                        _ => tell_once(&tell, told, owner, &text, format!("tell-him/{id}"), id).err(),
                    };
                }
                if owner.is_empty() {
                    return None;
                }
                let what = match rows.get(id).and_then(|row| freed_call(row, state_root.as_deref())) {
                    Some((file, _)) => format!("the owner's call is recorded: {}", file.chars().take(120).collect::<String>()),
                    None => "BLOCKER ended".to_owned(),
                };
                // A text that named its events says them; its own key, so a row freed of `--after` before is told again.
                let said = rows.get(id).filter(|r| fleetd_bones::row_block::after_wait(r.as_ref()).is_none()).and_then(|r| r.get("waits_for")?.as_str());
                let (key, what) = said.map_or_else(
                    || (format!("after-free/{id}"), what),
                    |words| (format!("wait-over/{id}"), format!("what it waited for has ended: {}", words.chars().take(120).collect::<String>())),
                );
                let (key, what) = undone(id).map_or((key, what), |(sha, why)| (format!("taken-out/{id}/{sha}"), why));
                let text = format!("[FYI] {id} is free: {what}");
                tell_once(&tell, told, owner, &text, key, id).err()
            }).collect();
            let blocks: Vec<_> = super::blockend::ended(&rows, &global, now).into_iter().filter(|b| !told.contains(&b.key)).collect();
            let mut end = |b: &super::blockend::Ended| -> Result<(), String> {
                use super::blockend::Act;
                if b.act != Act::Asks && !end_block(&b.id, b.rev, &b.text, now)? {
                    return Ok(());
                }
                if b.to.is_empty() {
                    return Ok(());
                }
                let line = match b.act {
                    Act::Asks => b.text.clone(),
                    Act::Returns => format!("[FYI] {} waits again; if what the helper found ends it, close it. {}", b.id, b.text),
                    Act::Answered | Act::Trial => {
                        format!("[FYI] {} is free: {}", b.id, b.text)
                    }
                };
                tell_once(&tell, told, &b.to, &line, b.key.clone(), &b.id).map(|_| ())
            };
            let unended: Vec<String> = blocks.iter().filter_map(|b| end(b).err().map(|why| format!("{}: {why}", b.id))).collect();
            let all_failed = failed.into_iter().chain(fyi_failed).chain(unended).collect::<Vec<_>>();
            match (due.is_empty() && blocks.is_empty(), all_failed.is_empty()) {
                (true, _) => (LOOK_S, Outcome::Unchanged),
                (false, true) => (LOOK_S, Outcome::Changed),
                (false, false) => (LOOK_S, Outcome::Failed(all_failed.join("; "))),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `full_sha` as [`asked`] takes it: a caller's checkout by path.
    fn after_full_sha(cwd: &Path, sha: &str) -> Option<(String, String)> {
        full_sha(Some(&cwd.to_string_lossy()), sha)
    }

    fn rows(list: Value) -> RowMap {
        list.as_object().unwrap().iter().map(|(id, row)| (id.clone(), Arc::new(row.as_object().unwrap().clone()))).collect()
    }

    #[test]
    fn a_row_is_freed_only_once_every_blocker_has_ended() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut all = json!({
            "task/1": {"state": "open", "comments": [{"by": "seat-a", "text": "DONE, landed"}]},
            "task/2": {"state": "open", "close_proposal": {"by": "seat-a", "at": 1.0, "reason": "all of it is done"}},
            "task/3": {"state": "open", "after": ["task/1"]},
            "task/4": {"state": "open", "after": ["task/1", "task/2"]},
            "task/5": {"state": "open", "after": ["task/9"]},
            "task/6": {"state": "open", "after": [format!("live:{sha}")], "after_repo": "/r"},
            "task/7": {"state": "open", "after": ["at:2099-12-26T00:00:00Z"]},
            "task/8": {"state": "open", "after": ["at:not-a-stamp"]},
        });
        let none = |_: &str, _: &str| false;
        let now = 1_800_000_000.0;
        assert!(freeable(&rows(all.clone()), now, &none).is_empty(), "a comment, a proposal with no commit and a missing row end nothing");
        assert!(freeable(&rows(all.clone()), now, &none).is_empty(), "an at: moment still ahead, and a stamp no one can read, hold their rows");
        all["task/1"]["state"] = json!("done");
        assert_eq!(freeable(&rows(all.clone()), now, &none), ["task/3"]);
        all["task/2"]["close_proposal"]["reason"] = json!(format!("landed {sha}: the line shows"));
        assert_eq!(freeable(&rows(all.clone()), now, &none), ["task/3", "task/4"]);
        all["task/3"]["after_freed"] = json!(5.0);
        all["task/7"]["after"] = json!(["at:2000-01-01T00:00:00Z"]);
        all["task/9"] = json!({"state": "open"});
        assert_eq!(
            freeable(&rows(all), now, &|repo, got| repo == "/r" && got == sha),
            ["task/4", "task/6", "task/7"],
            "an at: hold ends by itself at its moment"
        );
        let freed_taken_out = rows(json!({
            "task/10": {"state": "open", "after_freed": now - 5.0, "note": format!("free: live:{sha} was taken out of main")},
        }));
        assert!(!waiting(freed_taken_out.get("task/10").unwrap()));
        assert!(freeable(&freed_taken_out, now, &|_, _| true).is_empty());
    }

    #[test]
    fn a_past_stamp_is_refused_and_the_year_ahead_is_named_as_the_call_that_works() {
        let row_of = |_: &str| None;
        let no_sha = |_: &str| None;
        let global = std::env::temp_dir();
        let ask = |word: String| asked(None, &[word.as_str()], &row_of, &no_sha, &global, None);
        let now = crate::clock::now();
        let word = String::from("at:2000-01-02T16:05:00Z");
        let why = ask(word.clone()).unwrap_err();
        assert!(why.contains("--after at:2000-01-02T16:05:00Z is already past"), "{why}");
        // The answer names a call that WORKS: the same day and hour, the years on until the moment is no longer
        // more than an hour past.
        let named = crate::clock::parse_stamp(why.split("ahead is --after at:").nth(1).and_then(|t| t.split(',').next()).unwrap()).unwrap();
        assert!(named >= now - PAST_S, "the call named is still past: {why}");
        let day_and_hour = |t: f64| {
            let s = t.floor() as i64;
            let (_, m, d) = fleetd_infra::time::civil_from_days(s.div_euclid(86_400));
            (m, d, s.rem_euclid(86_400))
        };
        assert_eq!(day_and_hour(named), day_and_hour(crate::clock::parse_stamp(&word[3..]).unwrap()), "the day and hour are kept; only the years go on");
        // A stamp up to an hour past is taken as now, and one ahead is kept as it was.
        let recent = format!("at:{}", crate::clock::iso(now - 60.0));
        assert_eq!(ask(recent.clone()).unwrap().0, [recent]);
        let ahead = format!("at:{}", crate::clock::iso(now + 3600.0));
        assert_eq!(ask(ahead.clone()).unwrap().0, [ahead]);
    }

    #[test]
    fn freed_work_is_counted_from_the_rows_own_stamps_and_a_missing_one_is_unknown() {
        let why = |id: &str, _: &Map<String, Value>| format!("{id} has no place");
        let now = 200_000.0;
        assert_eq!(freed_line(&rows(json!({})), now, &why), "freed work: 0 freed in 24 h, longest wait now: none");
        let all = rows(json!({
            "task/1": {"state": "done", "after_freed": now - 9000.0, "after_begun": now - 8000.0},
            "task/2": {"state": "open", "after_freed": now - 9000.0, "after_begun": now - 100.0},
            "task/3": {"state": "done", "after_freed": now - 9000.0},
            "task/4": {"state": "open", "after_freed": now - 7500.0},
            "task/5": {"state": "open", "after_freed": now - 90_000.0},
        }));
        assert_eq!(
            freed_line(&all, now, &why),
            "freed work: 4 freed in 24 h, 1 begun within an hour (33 percent), 1 UNKNOWN (ended with no start stamp), longest wait now: task/5 25:00, because task/5 has no place"
        );
    }

    #[test]
    fn a_circle_and_an_unknown_row_are_refused_with_the_rows_named() {
        let all = rows(json!({"task/1": {"state": "open"}, "task/2": {"state": "open", "after": ["task/1"]}, "task/3": {"state": "open", "after": ["task/2"]}}));
        let row_of = |id: &str| all.get(id).map(|r| r.as_ref().clone());
        let no_sha = |_: &str| None;
        let _unused = ();
        let global = std::env::temp_dir();
        assert_eq!(
            asked(Some("task/1"), &["task/3"], &row_of, &no_sha, &global, None).unwrap_err(),
            "--after would close a circle: task/1 waits for task/3 waits for task/2 waits for task/1"
        );
        assert_eq!(asked(Some("task/1"), &["task/7", "task/8"], &row_of, &no_sha, &global, None).unwrap_err(), "--after names no such row: task/7, task/8");
        assert!(asked(None, &["7"], &row_of, &no_sha, &global, None).is_err());
        assert_eq!(asked(Some("task/3"), &["task/1", "task/1"], &row_of, &no_sha, &global, None).unwrap().0, ["task/1"]);
    }

    #[test]
    fn a_live_commit_is_read_from_the_live_checkouts_home_repo_when_the_callers_own_does_not_know_it() {
        let root = std::env::temp_dir().join(format!("after-live-home-{}-{}", std::process::id(), std::time::Duration::from_secs(0).as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        // The caller's own checkout: a folder of its own, holding a commit of its own and no other.
        let own = root.join("own");
        std::fs::create_dir_all(&own).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ran = crate::git::Git { timeout: std::time::Duration::from_secs(30) }.run(dir, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat());
            assert_eq!(ran.code, 0, "{args:?}: {}", ran.err);
            ran.out.trim().to_owned()
        };
        let repo = |dir: &Path, file: &str| {
            std::fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q"]);
            std::fs::write(dir.join(file), file).unwrap();
            git(dir, &["add", file]);
            git(dir, &["commit", "-q", "-m", file]);
            git(dir, &["rev-parse", "HEAD"])
        };
        let (own_commit, fleet_commit) = (repo(&own, "own"), repo(&root.join("fleet"), "fleet"));
        // The caller's own checkout knows ONLY its own commit; the fleet one it has never seen.
        let own_only = |sha: &str| if sha == own_commit { after_full_sha(&own, sha) } else { None };
        // The estate: the live release names fleet's checkout as its home repository.
        let estate = root.join("estate");
        let release = estate.join("releases").join("0123456789abcdef0123456789abcdef01234567");
        std::fs::create_dir_all(&release).unwrap();
        std::os::unix::fs::symlink(&release, estate.join("live")).unwrap();
        std::fs::write(release.join("artifact-manifest.json"), json!({"home_repo": root.join("fleet").to_str().unwrap()}).to_string()).unwrap();
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), json!({fleetd_infra::release_estate::ESTATE_ROOT_KEY: estate.to_str().unwrap()}).to_string()).unwrap();
        let row_of: fn(&str) -> Option<Map<String, Value>> = |_| None;
        // A commit of the caller's own checkout: read there, not from the live one.
        let (items, at) = asked(None, &[format!("live:{own_commit}").as_str()], &row_of, &own_only, &global, None).unwrap();
        assert_eq!(items, [format!("live:{own_commit}")]);
        assert_eq!(at.as_deref(), Some(git(&own, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).as_str()), "a commit of the caller's own checkout is read there first");
        // The same call from a folder that is NO checkout at all: the commit is fleet's, so it is read from the live checkout.
        let (items, at) = asked(None, &[format!("live:{fleet_commit}").as_str()], &row_of, &own_only, &global, None).unwrap();
        assert_eq!(items, [format!("live:{fleet_commit}")]);
        let mixed = [&format!("live:{own_commit}")[..], &format!("live:{fleet_commit}")[..]];
        assert!(asked(None, &mixed, &row_of, &own_only, &global, None).unwrap_err().contains("one repository"));
        assert_eq!(at.as_deref(), Some(git(&root.join("fleet"), &["rev-parse", "--path-format=absolute", "--git-common-dir"]).as_str()), "a commit no checkout of the caller knows is read from the live version's home repository");
        // Neither knows it: the refusal names both places.
        let why = asked(None, &["live:deadbeef"], &row_of, &own_only, &global, Some("/home/op/elsewhere")).unwrap_err();
        assert!(why.contains("no such commit in /home/op/elsewhere") && why.contains(root.join("fleet").to_str().unwrap()), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn named_in_reads_pure_waits_and_rejects_compound_timed_or_bare_sha_waits() {
        assert_eq!(named_in("the land-speed cures on task/25673 and task/24366").unwrap(), ["task/24366", "task/25673"]);
        assert_eq!(named_in("task/1 and task/2 go first").unwrap(), ["task/1", "task/2"]);
        assert_eq!(
            named_in("the rows task/25693 to task/25701 (50 filed items) go first; these take a lane that is free after them").unwrap().len(),
            9
        );
        assert_eq!(named_in("task/24120 reserve rule").unwrap(), ["task/24120"]);
        assert_eq!(named_in("task/25514, the first deal through the follower").unwrap(), ["task/25514"]);
        assert_eq!(named_in("task/24735").unwrap(), ["task/24735"]);
        assert_eq!(named_in("waits for live:945c2574afac and task/2").unwrap(), ["live:945c2574afac", "task/2"]);
        assert_eq!(named_in("task/1 and live:abcdef1").unwrap(), ["live:abcdef1", "task/1"]);
        assert_eq!(named_in("task/1 and task/2 to task/3").unwrap(), ["task/1", "task/2", "task/3"]);

        assert_eq!(named_in("a quiet hub hour; hub memory stalls task/24927"), None);
        assert_eq!(named_in("the version 945c2574afac live for seven hours; then the after number beside the before on task/25687"), None);
        assert_eq!(named_in("commit 945c2574afac on task/25687"), None);
        assert_eq!(named_in("task/5 and the release"), None);
        assert_eq!(named_in("task/5 plus the release"), None);
        assert_eq!(named_in("task/5 and 24h"), None);
        assert_eq!(named_in("task/5 until 12-27"), None);
    }

    /// danger: reached-people: a change in fabd is live by the front's word an hour before fabd runs it, and a row that waits for it is rung then.
    #[test]
    fn a_commit_of_fabd_has_not_gone_live_before_fabd_holds_it() {
        let root = std::env::temp_dir().join(format!("after-fabd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("rust/crates/fleetd-fab")).unwrap();
        let git = |args: &[&str]| {
            let ran = crate::git::Git { timeout: std::time::Duration::from_secs(30) }.run(&repo, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat());
            assert_eq!(ran.code, 0, "{args:?}: {}", ran.err);
            ran.out.trim().to_owned()
        };
        git(&["init", "-q"]);
        let commit = |file: &str| {
            std::fs::write(repo.join(file), file).unwrap();
            git(&["add", file]);
            git(&["commit", "-q", "-m", file]);
            git(&["rev-parse", "HEAD"])
        };
        // Each lands as a lane does: a merge on main's line.
        let land = |file: &str| {
            git(&["checkout", "-q", "--detach"]);
            let sha = commit(file);
            git(&["checkout", "-q", "-"]);
            git(&["merge", "-q", "--no-ff", "-m", "land", &sha]);
            git(&["rev-parse", "HEAD"])
        };
        let (base, fabd, other) = (commit("a"), land("rust/crates/fleetd-fab/x.rs"), land("b"));
        std::fs::create_dir_all(root.join("releases").join(&other)).unwrap();
        std::os::unix::fs::symlink(root.join("releases").join(&other), root.join("live")).unwrap();
        std::fs::write(root.join("settings.json"), json!({fleetd_infra::release_estate::ESTATE_ROOT_KEY: &root, "fabd_node.root": &root}).to_string()).unwrap();
        let runs = |sha: &str| std::fs::write(root.join("follow.jsonl"), format!("{}\n", json!({"at": "2099-01-01T00:00:00Z", "now": sha}))).unwrap();
        let held = |sha: &str| !is_live(&root, repo.to_str().unwrap(), sha);
        assert!(!held(&fabd), "with no reading of fabd it is said as before");
        runs(&base);
        assert!(held(&fabd) && !held(&other), "only a change to what fabd is built from waits for fabd");
        runs(&other);
        assert!(!held(&fabd));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn waits_over_skips_rows_still_held_by_after() {
        let now = 1_800_000_000.0;
        let all = rows(json!({
            "task/1": {"state": "done"},
            "task/2": {"state": "open"},
            "task/3": {"state": "open", "after": ["task/2"], "waits_for": "task/1 goes first", "due": now + 3600.0},
            "task/4": {"state": "open", "after": ["task/2"], "after_freed": now - 10.0, "waits_for": "task/1 goes first", "due": now + 3600.0},
            "task/5": {"state": "open", "waits_for": "task/1 goes first", "due": now + 3600.0},
        }));
        let none = |_: &str, _: &str| false;
        let mut got = waits_over(&all, now, &none, None);
        got.sort();
        assert_eq!(got, ["task/4", "task/5"], "task/3 still waits on open --after task/2");
    }

    #[test]
    fn a_his_call_row_is_held_until_a_call_began_after_its_stamp_and_then_freed_named() {
        let root = std::env::temp_dir().join(format!("after-his-call-{}-{}", std::process::id(), std::time::Duration::from_secs(0).as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        let calls = root.join("voice-calls");
        std::fs::create_dir_all(&calls).unwrap();
        let none = |_: &str, _: &str| false;
        let stamp = 1_800_000_000.0;
        let held = rows(json!({"task/1": {"state": "open", "after": [format!("{HIS_CALL}:{stamp}")]} }));

        // No sheet at all: the row holds.
        assert!(freeable_in(&held, stamp + 3600.0, &none, None, Some(&root), None).is_empty(), "no call sheet holds the row");
        // A sheet that began BEFORE the stamp does not free it.
        std::fs::write(calls.join("1799999000000.json"), "{}").unwrap();
        assert!(freeable_in(&held, stamp + 3600.0, &none, None, Some(&root), None).is_empty(), "a call before the stamp holds the row");
        // A sheet that began AFTER the stamp frees it, and names the sheet.
        std::fs::write(calls.join("1800000500000.json"), "{}").unwrap();
        assert_eq!(freeable_in(&held, stamp + 3600.0, &none, None, Some(&root), None), ["task/1"], "a call after the stamp frees the row");
        let waits = rows(json!({"task/2": {"state": "open", "after": [HIS_BACK]}, "task/3": {"state": "open", "after": [HIS_COMPUTER]}}));
        let freed = |place: Where| freeable_in(&waits, stamp, &none, None, None, Some(&|| place));
        assert_eq!([freed(Where::Computer).len(), freed(Where::Phone).len(), freed(Where::Gone).len(), freed(Where::Unknown).len()], [2, 1, 0, 0]);
        assert_eq!(freed(Where::Phone), ["task/2"]);
        assert_eq!(freed_call(held.get("task/1").unwrap(), Some(&root)), Some(("1800000500000.json".to_owned(), 1_800_000_500.0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_test_call_in_another_state_root_does_not_free_a_live_row() {
        let live = std::env::temp_dir().join(format!("after-his-call-live-{}-{}", std::process::id(), std::time::Duration::from_secs(0).as_nanos()));
        let test = std::env::temp_dir().join(format!("after-his-call-test-{}-{}", std::process::id(), std::time::Duration::from_secs(0).as_nanos()));
        let _ = std::fs::remove_dir_all(&live);
        let _ = std::fs::remove_dir_all(&test);
        std::fs::create_dir_all(live.join("voice-calls")).unwrap();
        std::fs::create_dir_all(test.join("voice-calls")).unwrap();
        // The test's own server wrote a sheet that began long after the stamp: it is a call of a test, on its own root.
        std::fs::write(test.join("voice-calls").join("1800000500000.json"), "{}").unwrap();
        let none = |_: &str, _: &str| false;
        let stamp = 1_800_000_000.0;
        let held = rows(json!({"task/1": {"state": "open", "after": [format!("{HIS_CALL}:{stamp}")]} }));
        assert!(
            freeable_in(&held, stamp + 3600.0, &none, None, Some(&live), None).is_empty(),
            "a sheet on another state root is a call of a test and frees nothing"
        );
        let _ = std::fs::remove_dir_all(&live);
        let _ = std::fs::remove_dir_all(&test);
    }
}
