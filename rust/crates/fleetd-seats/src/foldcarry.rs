//! `fleet seat fold <seat> --from-session [<id>]`: carry an EARLIER conversation of a seat into the one it runs now.
//!
//! The source is the id named, else the record's `session_prev` (crate::record keeps the session every change
//! replaced). A family whose store is a directory of its own (agy: `~/.gemini/antigravity-cli`) is read from a
//! quiet copy of the session's own entries ([`snapshot_home`]): cv refuses a store another live process writes
//! beside it, and the copy holds only links, so nothing is duplicated. The entries are the family recipe's
//! `FoldPort::session_entries`, each looked up through whatever links the account home holds: an agy account's
//! `brain/` and `conversations/` are links into one shared store, and a copy that walked only the home's own
//! directories took none of them.

use crate::recipe::split_words;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The verb's flag.
pub const FLAG: &str = "--from-session";
/// The most bytes a carry holds (about 40k tokens by cv's byte estimate): its hand-off, grounding and brief, then
/// the newest of its timeline.
pub const CARRY_BYTES: usize = 160_000;
/// The most bytes a distilled pack may hold here.
const PACK_CAP: usize = 64 << 20;
/// How long a carry waits for the hub's one cv read at a time (the cv wrapper's CV_LOCK_WAIT_S).
const CV_LOCK_WAIT_S: &str = "120";

/// cv's own section heads, in the order a pack carries them, and each one's share of [`CARRY_BYTES`] in percent. The
/// first line that starts with a head is that section; a verbatim message quoting a head comes after cv's own.
const SECTIONS: [(&str, usize); 4] = [("## 0b. Continuation state", 2), ("## 0. Hand-off", 25), ("## 1. Grounding", 15), ("## 2. Brief", 10)];
/// The timeline head: its newest part fills what the sections above leave.
const TIMELINE: &str = "## 3. Timeline";
/// What follows the timeline in a pack (facts, reads, notes): left in the pack.
const AFTER_TIMELINE: &str = "## 4. Facts";

/// One fold keep flag and the setting it overrides for this fold alone. The setting's own catalog bounds (`min`, `max`)
/// hold the flag's value to the same rule the setting itself is held to ([`crate::duty::settings::shipped_bounds`]),
/// never a second hand-kept floor: a value outside them is refused, named by the setting it would have set.
pub(crate) struct KeepFlag {
    /// The flag's word, and the name the verb's own usage prints (the same word, so the two cannot drift).
    pub(crate) flag: &'static str,
    /// Its value's setting: the one it overrides for this fold alone, and the one its bounds are read from.
    pub(crate) setting: &'static str,
}

/// The fold's keep flags: the caller's own choice of what a fold keeps whole, beside the settings that otherwise read it
/// (`compaction.fold_keep_recent_s` and friends). A value a flag carries wins over the setting for this fold alone.
pub(crate) const KEEP_FLAGS: [KeepFlag; 3] = [
    KeepFlag { flag: "--keep-recent-s", setting: crate::fold::KEEP_RECENT_SETTING },
    KeepFlag { flag: "--keep-recent-tokens", setting: crate::fold::KEEP_RECENT_TOKENS_SETTING },
    KeepFlag { flag: "--collapse-after-s", setting: crate::fold::COLLAPSE_AFTER_SETTING },
];

/// The three flags' words as one list, the shape a usage line prints them in.
pub fn keep_flag_words() -> Vec<&'static str> {
    KEEP_FLAGS.iter().map(|f| f.flag).collect()
}

/// The bounds a keep flag's value is held to: the setting it overrides' own `min`/`max` as whole numbers, falling back
/// to 0 and no ceiling when the catalog carries no row for it or names no bound (a floor below 0 is the caller's own).
pub(crate) fn keep_bounds(setting: &str) -> (i64, Option<i64>) {
    let (lo, hi) = crate::duty::settings::shipped_bounds(setting);
    let whole = |v: f64| -> Option<i64> {
        if v.is_finite() && v.fract() == 0.0 && (i64::MIN as f64..=i64::MAX as f64).contains(&v) { Some(v as i64) } else { None }
    };
    (lo.and_then(whole).unwrap_or(0), hi.and_then(whole))
}

/// What each keep flag's bounds are, as a line the verb can print beside the flag: the setting's own `min` and `max`,
/// read from the shipped catalog under the name of the setting the flag would have set. A flag whose setting the catalog
/// carries no bounds for is left out, so nothing names bounds the setting itself does not hold to.
pub fn keep_bounds_lines() -> Vec<String> {
    KEEP_FLAGS.iter().filter_map(|f| {
        let (lo, hi) = keep_bounds(f.setting);
        let hi = hi?;
        Some(format!("{} takes {} to {} ({}'s bounds)", f.flag, lo, hi, f.setting))
    }).collect()
}

/// One keep flag's name and its whole-number value, as [`take_keep_flags`] reads it.
type KeepFlagValue = (String, i64);

/// A whole number a keep flag carries, read under the bounds of the setting it overrides. `Err` names the flag, the
/// setting, the bounds and the value; a negative reads as below its own floor and an unreadable one as not a whole
/// number, so the two never share the same words and neither is taken.
fn keep_value(flag: &KeepFlag, raw: &str) -> Result<i64, String> {
    let (lo, hi) = keep_bounds(flag.setting);
    let n = raw.parse::<i64>().map_err(|_| format!("{} is not a whole number: {raw}", flag.flag))?;
    let hi = hi.unwrap_or(i64::MAX);
    if n < lo || n > hi {
        return Err(format!(
            "{} is outside the bounds of {} it covers ({lo} to {hi}): {raw}", flag.flag, flag.setting
        ));
    }
    Ok(n)
}

/// The keep flags taken out of a verb's words: the words without them, and one whole-number value per flag that was
/// given (`None` when absent). A value must read as a whole number and lie inside its own setting's bounds, and
/// `--flag=VALUE` and `--flag VALUE` both work; a missing, non-whole or out-of-bounds value is `Err`, naming the flag,
/// so the caller is told before a fold runs under a guess.
pub fn take_keep_flags(rest: &[String]) -> Result<(Vec<String>, Vec<KeepFlagValue>), String> {
    let (mut words, mut vals, mut i) = (Vec::new(), Vec::new(), 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        // The whole flag, or the flag and `=`: a longer word that only starts like one (`--keep-recent-seconds`) is left
        // for the verb to refuse, never read as this flag with the next word (the seat's name) as its value.
        let found = KEEP_FLAGS.iter().find_map(|f| match word.strip_prefix(f.flag)? {
            "" => Some((f, None)),
            tail => tail.strip_prefix('=').map(|v| (f, Some(v.to_owned()))),
        });
        match found {
            Some((flag, inline)) => {
                let (raw, consumed_next) = match inline {
                    Some(v) => (v, false),
                    None => (rest.get(i + 1).cloned().ok_or_else(|| format!("{} needs a whole number after it", flag.flag))?, true),
                };
                let n = keep_value(flag, &raw)?;
                if consumed_next { i += 1; }
                vals.push((flag.flag.to_owned(), n));
            }
            None => words.push(rest[i].clone()),
        }
        i += 1;
    }
    Ok((words, vals))
}

/// `--from-session [<id>]` taken out of a verb's words: the words without it, and `None` when it is absent,
/// `Some(None)` bare (the record's previous session), `Some(Some(id))` when a session id follows it.
pub fn take_flag(rest: &[String]) -> (Vec<String>, Option<Option<String>>) {
    let (mut words, mut from, mut i) = (Vec::new(), None, 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        if let Some(id) = word.strip_prefix(FLAG).and_then(|t| t.strip_prefix('=')) {
            from = Some(Some(id.to_owned()));
        } else if word == FLAG {
            match rest.get(i + 1).filter(|next| crate::census::valid_session_id(next)) {
                Some(id) => { from = Some(Some(id.clone())); i += 1; }
                None => from = Some(None),
            }
        } else {
            words.push(rest[i].clone());
        }
        i += 1;
    }
    (words, from)
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The conversation a carry reads: the id named, else the record's `session_prev`. Never the one it runs now, which
/// `fleet seat fold <seat>` folds in place.
pub fn source(record: &Map<String, Value>, named: Option<&str>) -> Result<String, String> {
    let id = match named {
        Some(id) => id,
        None => text(record, "session_prev").ok_or("its record names no earlier conversation (no session_prev); name one: --from-session <id>")?,
    };
    if !crate::census::valid_session_id(id) {
        return Err(format!("{id:?} is not a session id"));
    }
    if text(record, "session") == Some(id) {
        return Err(format!("{id} is the conversation it runs now; `fleet seat fold <seat>` folds that one in place"));
    }
    Ok(id.to_owned())
}

/// The literal `HOME=` its launch line sets before the program (`env HOME=/x agy ...`, `cd DIR && exec env HOME=/x agy ...`),
/// when it sets one.
pub(crate) fn launch_home(agent_cmd: &str) -> Option<PathBuf> {
    let words = split_words(agent_cmd).ok()?;
    let from = if words.first().is_some_and(|w| w == "cd") && words.get(2).is_some_and(|w| w == "&&") { 3 } else { 0 };
    for word in words.into_iter().skip(from) {
        match word.split_once('=') {
            Some(("HOME", home)) if home.starts_with('/') => return Some(PathBuf::from(home)),
            Some(_) => continue,
            None if matches!(word.as_str(), "env" | "exec") => continue,
            None => return None,
        }
    }
    None
}

/// Like [`launch_home`], also expanding `HOME=~` / `HOME=~/...` against `user_home`.
pub fn launch_home_for(agent_cmd: &str, user_home: &Path) -> Option<PathBuf> {
    let words = split_words(agent_cmd).ok()?;
    let from = if words.first().is_some_and(|w| w == "cd") && words.get(2).is_some_and(|w| w == "&&") { 3 } else { 0 };
    for word in words.into_iter().skip(from) {
        match word.split_once('=') {
            Some(("HOME", home)) if home.starts_with('/') => return Some(PathBuf::from(home)),
            Some(("HOME", home)) if home == "~" || home.starts_with("~/") => {
                return Some(crate::home::expand_tilde(home, user_home));
            }
            Some(_) => continue,
            None if matches!(word.as_str(), "env" | "exec") => continue,
            None => return None,
        }
    }
    None
}

/// The homes a family store is looked for under, in order: the one its launch line sets (the account it runs on now),
/// then fleet's own (the default account, where a seat ran before a switch moved it).
pub fn homes(record: &Map<String, Value>) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = text(record, "agent_cmd").and_then(launch_home).into_iter().collect();
    if let Some(own) = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()) {
        if !homes.contains(&own) { homes.push(own); }
    }
    homes
}

/// Where cv reads the earlier conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Located {
    /// A family store under `home`: the session's `entries` (`FoldPort::session_entries`) are read from a quiet copy.
    Store { home: PathBuf, entries: &'static [&'static str] },
    /// A transcript file cv reads by its path (a Claude seat's, in its config home).
    File(PathBuf),
    /// Neither was found here: cv resolves the id across every store it knows.
    Id,
}

/// Find the earlier conversation: in its family's own store (`FoldPort::session_store`) under each of `homes`, else as a
/// transcript in the seat's config home.
pub fn locate(record: &Map<String, Value>, session: &str, homes: &[PathBuf]) -> Located {
    let port = crate::recipe::program_row(record).and_then(|f| f.port);
    if let Some((rel, entries)) = port.and_then(|p| Some((entry(p.session_store?, session)?, p.session_entries))).filter(|(_, e)| !e.is_empty()) {
        for home in homes {
            if std::fs::symlink_metadata(home.join(&rel)).is_ok() {
                return Located::Store { home: home.clone(), entries };
            }
        }
    }
    match text(record, "config_home").and_then(|home| crate::facts::newest_transcript(home, session)) {
        Some(path) => Located::File(path),
        None => Located::Id,
    }
}

/// A `~/` store template with `{session}` filled, relative to its home.
fn entry(template: &str, session: &str) -> Option<PathBuf> {
    template.strip_prefix("~/").map(|tail| PathBuf::from(tail.replace("{session}", session)))
}

/// Link each of `entries` (`FoldPort::session_entries`) that `home` holds for `session` into the same place under
/// `into`: the session's own entries, found through any link the home holds, and none of the store's shared ones a
/// live process rewrites. How many it linked; none of them is a refusal that names each one looked for.
// writes: fleet's own
pub fn snapshot_home(home: &Path, entries: &[&str], session: &str, into: &Path) -> Result<usize, String> {
    let mut linked = 0;
    for rel in entries.iter().filter_map(|t| entry(t, session)) {
        let from = home.join(&rel);
        if std::fs::metadata(&from).is_err() { continue; }
        let to = into.join(&rel);
        if let Some(place) = to.parent() {
            std::fs::create_dir_all(place).map_err(|e| format!("{}: {e}", place.display()))?;
        }
        std::os::unix::fs::symlink(&from, &to).map_err(|e| format!("{}: {e}", to.display()))?;
        linked += 1;
    }
    if linked == 0 {
        let looked: Vec<String> = entries.iter().filter_map(|t| entry(t, session)).map(|rel| home.join(rel).display().to_string()).collect();
        return Err(format!("none of {session}'s store entries is under {}: {}", home.display(), looked.join(", ")));
    }
    Ok(linked)
}

/// A section's text cut to `budget` bytes: its head and its end, the cut said.
fn clip(section: &str, budget: usize) -> String {
    if section.len() <= budget { return section.to_owned(); }
    let head = floor(section, budget * 2 / 3);
    let tail = ceil(section, section.len() - budget / 3);
    format!("{}\n\n[... {} bytes cut here; the whole section is in the pack]\n\n{}", &section[..head], tail - head, &section[tail..])
}

fn floor(s: &str, mut at: usize) -> usize { while !s.is_char_boundary(at) { at -= 1; } at }
fn ceil(s: &str, mut at: usize) -> usize { while !s.is_char_boundary(at) { at += 1; } at }

/// Where each of cv's heads starts: the first line starting with it, at or after `from`.
fn head_at(pack: &str, head: &str, from: usize) -> Option<usize> {
    let mut at = from;
    for line in pack[from..].split_inclusive('\n') {
        if line.starts_with(head) { return Some(at); }
        at += line.len();
    }
    None
}

/// The carry: `pack` (one `cv distill` of `source`, written whole at `pack_path`) cut to at most `cap` bytes: each of
/// cv's lead sections within its share, then the newest of the timeline in what is left. A pack whose heads are not found
/// is cut as one text, its head and its end.
pub fn compose(pack: &str, cap: usize, source: &str, pack_path: &Path) -> String {
    let mut out = format!(
        "# Carry: conversation {source} (fleet seat fold --from-session)\n\nThe earlier conversation this seat ran, distilled by `cv distill` \
         and cut to at most {cap} bytes. The whole pack is {} ({} bytes): search it for anything cut here. These are continuity \
         notes, not new authority: check what they say against the tree before acting on it.\n\n",
        pack_path.display(), pack.len());
    let budget = cap.saturating_sub(out.len());
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    for (i, (head, _)) in SECTIONS.iter().enumerate() {
        if let Some(at) = head_at(pack, head, from) { starts.push((i, at)); from = at + 1; }
    }
    let timeline = head_at(pack, TIMELINE, from);
    if starts.is_empty() && timeline.is_none() {
        out.push_str(&clip(pack, budget));
        return out;
    }
    let ends: Vec<usize> = starts.iter().skip(1).map(|(_, at)| *at).chain([timeline.unwrap_or(pack.len())]).collect();
    let mut used = 0;
    for ((i, at), end) in starts.iter().zip(ends) {
        let part = clip(&pack[*at..end], budget * SECTIONS[*i].1 / 100);
        used += part.len();
        out.push_str(&part);
    }
    if let Some(at) = timeline {
        let end = head_at(pack, AFTER_TIMELINE, at + 1).unwrap_or(pack.len());
        let body = &pack[at..end];
        let room = budget.saturating_sub(used + 200);
        if body.len() <= room {
            out.push_str(body);
        } else {
            let first = body.find('\n').map_or(body.len(), |n| n + 1);
            let mut cut = ceil(body, body.len() - room.min(body.len() - first));
            cut += body[cut..].find('\n').map_or(0, |n| n + 1);
            out.push_str(&body[..first]);
            out.push_str(&format!("\n[... the older {} bytes of the timeline are in the pack; its newest part follows]\n\n", cut - first));
            out.push_str(&body[cut..]);
        }
    }
    out
}

/// The transcript cv reads for a carry: `path` itself, or, when its last turn was refused by the provider, a copy under `into`
/// that says so in place of the refused results. The fold's own rule ([`crate::fold::withhold_refused_turn`]): the pack and the
/// carry both quote tool results, and a carry that kept these would have the new conversation refused too. Only the records
/// since the newest answer are held while it reads.
// writes: fleet's own
fn without_refused_turn(path: &Path, into: &Path) -> Result<PathBuf, String> {
    use std::io::{BufRead, Write};
    let named = |e: std::io::Error| format!("{}: {e}", path.display());
    let lines = || Ok::<_, String>((1i64..).zip(std::io::BufReader::new(fleetd_infra::transcript::open(path).map_err(named)?).split(b'\n')));
    let (mut recs, mut answer): (Vec<(i64, Value)>, Option<String>) = (Vec::new(), None);
    for (n, line) in lines()? {
        let Ok(rec) = serde_json::from_slice::<Value>(&line.map_err(named)?) else { continue };
        if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) { continue; }
        if crate::fold::provider_answer(&rec) {
            let id = rec.pointer("/message/id").and_then(Value::as_str).map(str::to_owned);
            if id.is_none() || id != answer { recs.clear(); }
            answer = id;
        }
        recs.push((n, rec));
    }
    let Some(refused) = crate::fold::withhold_refused_turn(&mut recs).filter(|w| !w.lines.is_empty()) else { return Ok(path.to_owned()) };
    let held: std::collections::BTreeMap<i64, Value> = recs.into_iter().filter(|(n, _)| refused.lines.contains(n)).collect();
    std::fs::create_dir_all(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let copy = into.join(path.file_name().unwrap_or_default());
    let mut out = std::io::BufWriter::new(std::fs::File::create(&copy).map_err(|e| format!("{}: {e}", copy.display()))?);
    for (n, line) in lines()? {
        let line = line.map_err(named)?;
        let kept = held.get(&n).map(|rec| rec.to_string().into_bytes()).unwrap_or(line);
        out.write_all(&kept).and_then(|()| out.write_all(b"\n")).map_err(|e| format!("{}: {e}", copy.display()))?;
    }
    out.flush().map_err(|e| format!("{}: {e}", copy.display()))?;
    Ok(copy)
}

/// What a carry made.
#[derive(Debug, Clone)]
pub struct Made {
    /// The carry file the seat reads first.
    pub carry: PathBuf,
    pub carry_bytes: usize,
    /// cv's whole pack beside it.
    pub pack: PathBuf,
    pub pack_bytes: usize,
    /// What cv read: a store copy, a path or an id.
    pub read: String,
}

/// Run `cv distill` on the earlier conversation and write its pack and its carry under `work_dir`.
// writes: fleet's own
pub fn make(cv_exe: &str, located: &Located, source: &str, work_dir: &Path, timeout: Duration) -> Result<Made, String> {
    std::fs::create_dir_all(work_dir).map_err(|e| format!("{}: {e}", work_dir.display()))?;
    let mut cmd = std::process::Command::new(cv_exe);
    cmd.env("CV_LOCK_WAIT_S", CV_LOCK_WAIT_S).args(["distill", "--frozen"]);
    let quiet = work_dir.join("home");
    let read = match located {
        Located::Store { home, entries } => {
            let linked = snapshot_home(home, entries, source, &quiet)?;
            cmd.env("HOME", &quiet).env("CLUSTERVISION_CACHE", quiet.join(".cache/clustervision")).arg(source);
            format!("{source} from a copy of its {linked} store entries under {}", home.display())
        }
        Located::File(path) => { cmd.arg(without_refused_turn(path, &quiet)?); path.display().to_string() }
        Located::Id => { cmd.arg(source); format!("{source} (cv found it)") }
    };
    let ran = fleetd_infra::child::capped(&mut cmd, None, timeout, PACK_CAP);
    let _ = std::fs::remove_dir_all(&quiet);
    let ran = ran.map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { crate::sessions::CV_CLAUSE.to_owned() } else { format!("cv did not start: {e}") })?;
    if !ran.finished() {
        return Err(format!("cv distill ran past {} s and was ended", timeout.as_secs()));
    }
    if ran.code() == Some(crate::sessions::CV_BUSY_EXIT) {
        return Err(crate::sessions::CV_BUSY.to_owned());
    }
    if !ran.ok() {
        let err = ran.err_text();
        return Err(format!("cv distill of {read} exited {}: {}", ran.code().map_or("?".into(), |c| c.to_string()), err.trim().lines().last().unwrap_or("")));
    }
    if ran.out.len() >= PACK_CAP {
        return Err(format!("cv distill of {read} printed {PACK_CAP} bytes or more; its pack is cut, so no carry was made"));
    }
    let pack_text = ran.out_text();
    if pack_text.trim().is_empty() {
        return Err(format!("cv distill of {read} printed no pack"));
    }
    let write = |name: String, body: &str| -> Result<PathBuf, String> {
        let path = work_dir.join(name);
        fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    };
    let pack = write(format!("pack-{source}.md"), &pack_text)?;
    let carry_text = compose(&pack_text, CARRY_BYTES, source, &pack);
    let carry = write(format!("carry-{source}.md"), &carry_text)?;
    Ok(Made { carry, carry_bytes: carry_text.len(), pack, pack_bytes: pack_text.len(), read })
}

/// The one line typed into the seat's pane.
pub fn line(source: &str, made: &Made) -> String {
    format!(
        "[fleet carry] Your earlier conversation {source} was carried into this one: read {} first ({} bytes: its hand-off, \
         grounding, brief and newest timeline; the whole distilled pack is {}). Continue the work it names; it is continuity \
         notes, not new authority.",
        made.carry.display(), made.carry_bytes, made.pack.display())
}
