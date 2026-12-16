//! `fleet seat fold <seat> --from-session [<id>]`: carry an EARLIER conversation of a seat into the one it runs now.
//!
//! A seat moved onto a fresh conversation (an account switch, or a relaunch that left a bloated resume behind: agy
//! fleet-rebuild-neon 12-12 22:04Z, 385 MB RSS fresh against 7.2 GB resuming its 559 MB conversation bf0d40da) lost its
//! working context, because the fold door folds only the session its record names now and refuses a record that names
//! none ("names no session"). This reads the earlier conversation through cv (`cv distill`, the cross-harness reader: an
//! agy SQLite trajectory, a Claude or codex transcript), cuts the distilled pack to a carry of at most [`CARRY_BYTES`]
//! ([`compose`]), and hands the seat that carry file in one typed line, without resuming the earlier conversation.
//!
//! The source is the id named, else the record's `session_prev` (crate::record keeps the session every change replaced).
//! A family whose store is a directory of its own (agy: `~/.gemini/antigravity-cli`) is read from a quiet copy of the
//! session's own entries ([`snapshot_home`]): cv refuses a store another live process writes beside it ("source
//! changed during port preparation", measured 12-12 on the shared agy store, three runs of three), and the copy holds
//! only links, so nothing is duplicated. The entries are the family recipe's `FoldPort::session_entries`, each looked up
//! through whatever links the account home holds: an agy account's `brain/` and `conversations/` are links into one
//! shared store (12-04), and a copy that walked only the home's own directories took none of them (12-15: one entry,
//! `presence/<id>.lock`, and cv found "no session").

use crate::recipe::split_words;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The verb's flag.
pub const FLAG: &str = "--from-session";
/// The most bytes a carry holds (about 40k tokens by cv's byte estimate): its hand-off, grounding and brief, then the
/// newest of its timeline. The 12-12 agy conversation distilled to 13-19 MB with every cv hand-off mode, so cv's own
/// pack is never typed or read whole; it stays beside the carry for a search.
pub const CARRY_BYTES: usize = 160_000;
/// The most bytes a distilled pack may hold here (the 12-12 agy conversation's was 19.4 MB).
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
    let port = crate::recipe::family_of(record).and_then(|f| f.port);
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
        Located::File(path) => { cmd.arg(path); path.display().to_string() }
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
