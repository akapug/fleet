//!   source `chat-asks`        scans `<chat_dir>/*.jsonl` and `<chat_dir>/dm/*.jsonl` past a per-room
//!   `(dev, ino, offset)` cursor in cross-room time order, emitting `ask.posted`,
//!   `ask.reply` and `ask.rerouted`, and recording each sender's newest row for
//!   `fleetd_bones::outbound::LastRows`.
//!   tick `ask-lanes`          checks open asks' named branch/worktree reflogs for a commit after the ask.
//!   tick `ask-landed`         checks open asks' named branches for ancestry of `origin/main`.
//!   projection `asks`         `fleet q asks [--seat S] [--all]`.
//!   sub `ask-first-commit`    opens `first-commit/<id>` on the asker due 30 min after
//!   the ask; breach runs remedy `ask-wake` (skipped on `late_read`).
//!   sub `ask-decline-handback` opens `decline-handback/<id>` on the decliner when a decline names no
//!   hand-back; breach runs remedy `decline-handback`.

use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::health_passes::clock_hm;
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::outbound::LastRows;
use fleetd_bones::{Bones, Opener};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::{civil_from_days, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SOURCE: &str = "timer:kernel:source:chat-asks";
pub const TICK_LANES: &str = "timer:kernel:tick:ask-lanes";
pub const TICK_LANDED: &str = "timer:kernel:tick:ask-landed";
pub const SUB_FIRST_COMMIT: &str = "timer:kernel:sub:ask-first-commit";
pub const SUB_DECLINE_HANDBACK: &str = "timer:kernel:sub:ask-decline-handback";
pub const REMEDY_WAKE: &str = "ask-wake";
pub const REMEDY_HANDBACK: &str = "decline-handback";

const OPEN: &str = "open";
const MET: &str = "met";
const DECLINED: &str = "declined";
const RETAIN_HORIZONS: f64 = 2.0;
/// Default minutes after an open build ask before the first-commit obligation wakes the asker.
const FIRST_COMMIT_MIN: f64 = 30.0;

pub type SeatNames = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;
pub type AsksReader = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

pub struct Binds {
    pub chat_dir: PathBuf,
    pub repo: Option<PathBuf>,
    pub seats: Option<SeatNames>,
    pub tell: Tell,
    pub first_commit_min: Option<f64>,
}

pub struct Handle {
    state: Arc<Mutex<AsksState>>,
    root: PathBuf,
}

impl Handle {
    pub fn last_rows(&self) -> LastRows {
        let state = Arc::clone(&self.state);
        Arc::new(move || {
            let guard = hold(&state);
            if let Some(why) = &guard.last_err {
                return Err(why.clone());
            }
            Ok(guard.last_post.clone())
        })
    }

    pub fn reader(&self) -> AsksReader {
        let (state, root) = (Arc::clone(&self.state), self.root.clone());
        Arc::new(move |args: &[String]| query_state(&hold(&state), args, crate::clock::now(), &Knobs::of(&values(&root))))
    }
}

struct Knobs {
    horizon_s: f64,
    outbound_horizon_s: f64,
    window_s: f64,
    look_s: f64,
    scan_tail_bytes: u64,
    poll_s: f64,
    decline_words: BTreeSet<String>,
    ruling_words: BTreeSet<String>,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Self {
        let num = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).unwrap_or(d);
        /// Words that close an ask as declined.
        const DECLINE_WORDS: &[&str] = &["decline", "declined", "declining"];
        /// Words that close an ask with a ruling/decision.
        const RULING_WORDS: &[&str] = &[
            "ruling", "ruled", "decided", "decision", "merged", "adopted", "superseded", "settled",
        ];
        const HORIZON_HOURS: f64 = 12.0;
        const OUTBOUND_HORIZON_HOURS: f64 = 24.0;
        const LOOK_S: f64 = 60.0;
        Self {
            horizon_s: HORIZON_HOURS * 3600.0,
            outbound_horizon_s: OUTBOUND_HORIZON_HOURS * 3600.0,
            window_s: FIRST_COMMIT_MIN * 60.0,
            look_s: LOOK_S,
            scan_tail_bytes: crate::books::ASKS_SCAN_TAIL_BYTES,
            poll_s: num("bones.poll_s", 60.0).max(1.0),
            decline_words: DECLINE_WORDS.iter().map(|s| (*s).to_owned()).collect(),
            ruling_words: RULING_WORDS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

type Cursor = (u64, u64, u64);
type LaneSpec = (String, String);

#[derive(Clone, Debug)]
struct AskRecord {
    id: String,
    from: String,
    to: Vec<String>,
    via: Vec<String>,
    lanes: Vec<LaneSpec>,
    room: Option<String>,
    at: f64,
    state: String,
    by: Option<String>,
    closed_at: Option<f64>,
    rebound: bool,
    decliner: Option<String>,
}

#[derive(Clone, Debug)]
struct OutboundTrack {
    from_low: String,
    to: BTreeSet<String>,
    answered: BTreeSet<String>,
    room: String,
    dm: bool,
    at: f64,
}

struct ColdOutbound {
    id: String,
    at: f64,
    to: Vec<String>,
    payload: Map<String, Value>,
}

#[derive(Default)]
struct AsksState {
    asks: BTreeMap<String, AskRecord>,
    outbound: BTreeMap<String, OutboundTrack>,
    cursors: BTreeMap<PathBuf, Cursor>,
    last_post: BTreeMap<String, (f64, Option<String>)>,
    last_err: Option<String>,
    /// False until the initial cold-start scan completes; on the first pass, already-answered
    /// outbound asks are folded locally and omitted from the kernel event ring (`bones.ring_events`).
    seeded: bool,
}

fn at_time(epoch: f64) -> SystemTime {
    super::safe_system_time(epoch)
}

fn clock_day_hm(epoch: f64) -> String {
    let s = epoch.floor() as i64;
    let (_, m, d) = civil_from_days(s.div_euclid(86_400));
    let rem = s.rem_euclid(86_400);
    format!("{m:02}-{d:02} {:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

fn is_seat_token(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

pub(super) fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn is_sha_token(s: &str) -> bool {
    (7..=40).contains(&s.len()) && is_hex(s) && s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().any(|b| b.is_ascii_lowercase())
}

fn extract_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'.' | b'-' | b'@'))) {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_lowercase() || bytes[end].is_ascii_digit() || matches!(bytes[end], b'.' | b'_' | b'-')) {
                end += 1;
            }
            let cand = text[start..end].trim_end_matches('.');
            if is_seat_token(cand) && !out.iter().any(|x| x == cand) {
                out.push(cand.to_owned());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn addressees(row: &Map<String, Value>, sender: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(dm) = row.get("dm").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if dm != sender && is_seat_token(dm) {
            out.push(dm.to_owned());
        }
    }
    for m in extract_mentions(text) {
        if m != sender && !out.contains(&m) {
            out.push(m);
        }
    }
    out
}

/// `CLASS:` / `CURE:` structured field labels, or an `INSTANCE-BRIDGE: <why> -> <the class row>` line.
fn names_its_class(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut pos = 0;
    while let Some(i) = keyword_at(bytes, pos, b"INSTANCE-BRIDGE:") {
        let line = &text[i + "INSTANCE-BRIDGE:".len()..];
        let line = line.split('\n').next().unwrap_or("");
        if let Some((a, b)) = line.split_once("->") {
            if field_ok(a) && field_ok(b) {
                return true;
            }
        }
        pos = i + 1;
    }
    let mut pos = 0;
    while let Some(i) = keyword_at(bytes, pos, b"CLASS") {
        pos = i + "CLASS".len();
        if preceded_by_prose_determiner(&text[..i]) {
            continue;
        }
        if !label_field(&text[pos..]).is_some_and(field_ok) {
            continue;
        }
        let mut cpos = pos;
        while let Some(j) = keyword_at(bytes, cpos, b"CURE") {
            cpos = j + "CURE".len();
            if preceded_by_prose_determiner(&text[..j]) {
                continue;
            }
            if label_field(&text[cpos..]).is_some_and(field_ok) {
                return true;
            }
        }
    }
    false
}

/// Whether `prefix` ends with an English article/determiner immediately before `CLASS:`/`CURE:`
/// on the same line (e.g. `THE CLASS: ...` or `SAME CLASS: ...`), marking prose rather than a brief field.
fn preceded_by_prose_determiner(prefix: &str) -> bool {
    let line = prefix.rsplit('\n').next().unwrap_or(prefix).trim_end_matches([' ', '\t', '*', '_', '`']);
    let word = line.rsplit(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    matches!(
        word.to_ascii_lowercase().as_str(),
        "the" | "a" | "an" | "this" | "that" | "same" | "its" | "our" | "your" | "my" | "one"
            | "his" | "her" | "their" | "no" | "any" | "every" | "each" | "another" | "word" | "words"
    )
}

fn keyword_at(bytes: &[u8], from: usize, keyword: &[u8]) -> Option<usize> {
    let mut i = from;
    while i + keyword.len() <= bytes.len() {
        if &bytes[i..i + keyword.len()] == keyword
            && (i == 0 || !matches!(bytes[i - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'))
            && bytes
                .get(i + keyword.len())
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The field declared by a `CLASS:` or `CURE:` label: requires an explicit `:` separator right after
/// the keyword (allowing optional spaces/tabs or markdown `*`/`\`` before `:`), returning the rest of the line.
fn label_field(rest: &str) -> Option<&str> {
    let line = rest.split('\n').next().unwrap_or("");
    let after_colon = line.trim_start_matches([' ', '\t', '*', '`']).strip_prefix(':')?;
    Some(after_colon.trim_start_matches([' ', '\t', '*', '`']))
}

fn field_ok(field: &str) -> bool {
    let f = field.trim().trim_matches(['`', '\'', '"']).trim();
    !f.is_empty() && !f.starts_with('<')
}

fn asks_nothing(head: &str) -> bool {
    let clean = head.trim_start_matches([' ', '\t', '*', '_', '`']);
    let lead = fleetd_chat::address::lead_tokens(clean);
    if fleetd_chat::address::has_tag(&lead, "ACT") {
        return false;
    }
    let declared = |tag: &str| fleetd_chat::address::has_tag(&lead, tag);
    if declared("FYI") || declared("DONE") || declared("ABORT") || report_trailer(head) {
        return true;
    }
    let after_lead = clean[lead.len()..].trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '*' | '_' | '`' | ':' | '-' | '—' | ',' | ';')
    });
    let first_word = after_lead.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    first_word.eq_ignore_ascii_case("withdrawn")
}

fn report_trailer(head: &str) -> bool {
    let t = head.trim_end();
    t.ends_with("[DONE]") || t.ends_with("[ABORT]")
}

fn safe_rel_lane(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.bytes().any(|b| b < 0x20 || b == 0x7f)
        && name.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn lanes_named(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '`' | '"' | '\'')) {
        let tok = raw.trim_end_matches(['.', ':']);
        if tok.starts_with("lane/") || tok.starts_with("wt/") {
            let name = tok.to_owned();
            if name.len() > 3 && safe_rel_lane(&name) && !out.iter().any(|(_, n)| n == &name) {
                out.push(("branch".to_owned(), name));
            }
        } else if let Some(idx) = tok.find("-wt/") {
            let rest = &tok[idx + 4..];
            let wt = rest.split('/').next().unwrap_or("");
            if safe_rel_lane(wt) && !out.iter().any(|(_, n)| n == wt) {
                out.push(("worktree".to_owned(), wt.to_owned()));
            }
        }
    }
    out
}

fn extract_row_ids_and_shas(text: &str, self_id: &str, reply_to: Option<&str>, known_asks: &BTreeMap<String, AskRecord>) -> (BTreeSet<String>, Vec<String>) {
    let mut ids = BTreeSet::new();
    if let Some(r) = reply_to.filter(|s| !s.is_empty()) {
        ids.insert(r.to_owned());
    }
    let mut shas = Vec::new();
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if tok.len() == 12 && is_hex(tok) {
            ids.insert(tok.to_owned());
        }
        if is_sha_token(tok)
            && tok != self_id
            && reply_to != Some(tok)
            && !known_asks.contains_key(tok)
            && shas.len() < 5
            && !shas.iter().any(|s| s == tok)
        {
            shas.push(tok.to_owned());
        }
    }
    (ids, shas)
}

fn lower_words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn is_rebound(text: &str) -> bool {
    let low = text.to_lowercase();
    for pat in ["handed it to", "handed to", "handed back", "handing back", "re-routed to", "rerouted to", "back to", "gave it to"] {
        if low.contains(pat) {
            return true;
        }
    }
    (low.contains("hand it back") || low.contains("hand back")) && !extract_mentions(text).is_empty()
}

pub(crate) fn room_files(chat_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    for (dir, prefix) in [(chat_dir.to_path_buf(), ""), (chat_dir.join("dm"), "dm/")] {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot list {}: {e}", dir.display())),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".jsonl") else { continue };
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                out.push((format!("{prefix}{stem}"), path));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub(crate) fn read_new_lines(path: &Path, cursor: Option<Cursor>, now: f64, back_s: f64, tail_bytes: u64) -> Result<Option<(Cursor, Vec<String>)>, String> {
    // Fast path for unchanged regular files: one lstat instead of open(O_NOFOLLOW)+fstat+close across ~150 rooms/wakeup.
    if let Some((p_dev, p_ino, p_off)) = cursor {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() && meta.dev() == p_dev && meta.ino() == p_ino && meta.len() == p_off => {
                return Ok(Some(((p_dev, p_ino, p_off), Vec::new())));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut f = match open_no_follow(path, &mut opts, false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {}: {e}", path.display())),
    };
    let meta = f.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?;
    let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
    let (start, drop_first) = match cursor {
        Some((p_dev, p_ino, p_off)) if p_dev == dev && p_ino == ino && p_off <= len => (p_off, false),
        _ => {
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(now, |d| d.as_secs_f64());
            if now - mtime > back_s {
                return Ok(Some(((dev, ino, len), Vec::new())));
            }
            let s = len.saturating_sub(tail_bytes);
            (s, s > 0)
        }
    };
    if start >= len {
        return Ok(Some(((dev, ino, len), Vec::new())));
    }
    f.seek(SeekFrom::Start(start)).map_err(|e| format!("seek {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| format!("read {}: {e}", path.display()))?;
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok(Some(((dev, ino, start), Vec::new())));
    };
    let end = start + (last_nl as u64) + 1;
    let slice = if drop_first {
        buf[..=last_nl].iter().position(|&b| b == b'\n').map_or(&buf[..0], |i| &buf[i + 1..=last_nl])
    } else {
        &buf[..=last_nl]
    };
    let lines = String::from_utf8_lossy(slice).lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect();
    Ok(Some(((dev, ino, end), lines)))
}

fn open_asks<'a>(state: &'a AsksState, now: f64, horizon_s: f64, seat: Option<&str>) -> Vec<&'a AskRecord> {
    let mut out: Vec<_> = state
        .asks
        .values()
        .filter(|r| r.state == OPEN && now - r.at <= horizon_s && seat.is_none_or(|s| r.from == s))
        .collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    out
}

fn query_state(state: &AsksState, args: &[String], now: f64, knobs: &Knobs) -> Vec<String> {
    let seat = args.windows(2).find(|w| w[0] == "--seat").map(|w| w[1].as_str());
    let all = args.iter().any(|a| a == "--all");
    let open = open_asks(state, now, knobs.horizon_s, seat);
    let late = open.iter().filter(|r| now - r.at >= knobs.window_s).count();
    let suffix = seat.map_or_else(String::new, |s| format!(" (asked by @{s})"));
    let head = format!(
        "asks with no first commit past {}m: {late}; open: {}{suffix}",
        (knobs.window_s / 60.0) as i64,
        open.len()
    );
    let mut rows: Vec<&AskRecord> = if all {
        state.asks.values().filter(|r| seat.is_none_or(|s| r.from == s)).collect()
    } else {
        open
    };
    rows.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    let start = rows.len().saturating_sub(60);
    let mut lines = vec![head];
    for r in &rows[start..] {
        let lanes = if r.lanes.is_empty() {
            "no lane named".to_owned()
        } else {
            r.lanes.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>().join(",")
        };
        let to = r.to.iter().map(|t| format!("@{t}")).collect::<Vec<_>>().join(",");
        let tail = r.by.clone().unwrap_or_else(|| format!("open {}m", ((now - r.at).max(0.0) / 60.0) as i64));
        lines.push(format!("  {} {} @{} -> {to}  [{}] {lanes}: {tail}", clock_day_hm(r.at), r.id, r.from, r.state));
    }
    lines
}

/// Resolve `tok` to `(full_sha, short_refname)` when a ref in `repo` points directly at that
/// commit, querying only `--points-at=<full>` instead of dumping every ref in the repository.
/// Results are memoized per `chat-asks` pass by token.
fn ref_tip_lookup(
    repo: &Path,
    tok: &str,
    cache: &mut BTreeMap<String, Option<(String, String)>>,
) -> Option<(String, String)> {
    if let Some(hit) = cache.get(tok) {
        return hit.clone();
    }
    let found = (|| {
        let full = if tok.len() == 40 {
            tok.to_owned()
        } else {
            git_out(repo, &["rev-parse", "--verify", &format!("{tok}^{{commit}}")])?
        };
        let out = git_out(
            repo,
            &["for-each-ref", &format!("--points-at={full}"), "--format=%(objectname) %(refname)"],
        )?;
        let name = out.lines().rev().find_map(|l| {
            let (sha, name) = l.split_once(' ')?;
            if sha != full {
                return None;
            }
            let short = name
                .strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/remotes/"))
                .unwrap_or(name);
            Some(short.to_owned())
        })?;
        Some((full, name))
    })();
    cache.insert(tok.to_owned(), found.clone());
    found
}

fn names_a_ref_tip(
    text: &str,
    repo: &Path,
    cache: &mut BTreeMap<String, Option<(String, String)>>,
) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| is_sha_token(tok) && ref_tip_lookup(repo, tok, cache).is_some())
}

struct ChatAsks {
    state: Arc<Mutex<AsksState>>,
    chat_dir: PathBuf,
    repo: Option<PathBuf>,
    root: PathBuf,
    seats: Option<SeatNames>,
    window_s: f64,
    next_scan: Option<SystemTime>,
}

impl Body for ChatAsks {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        // A dir wake can win the clock turn even when the deadline is also due. Always
        // compare to the original beat and re-arm only the remainder, never a new second.
        const BEAT: Duration = Duration::from_secs(1);
        if ctx.trigger.starts_with("dir:") {
            if let Some(left) = self.next_scan.and_then(|at| at.duration_since(ctx.now).ok()) {
                if !left.is_zero() && left <= BEAT {
                    ctx.wake_in(left);
                    return Outcome::Unchanged;
                }
            }
        }
        self.next_scan = None;
        let now = secs(ctx.now);
        let knobs = Knobs::of(&values(&self.root));
        let files = match room_files(&self.chat_dir) {
            Ok(f) => f,
            Err(why) => {
                hold(&self.state).last_err = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        let back_s = (RETAIN_HORIZONS * knobs.horizon_s).max(RETAIN_HORIZONS * knobs.outbound_horizon_s);
        let mut batch: Vec<(f64, String, Map<String, Value>)> = Vec::new();
        let mut next_cursors = BTreeMap::new();
        {
            let guard = hold(&self.state);
            for (room, path) in files {
                let cur = guard.cursors.get(&path).copied();
                match read_new_lines(&path, cur, now, back_s, knobs.scan_tail_bytes) {
                    Ok(Some((end, lines))) => {
                        if cur != Some(end) {
                            next_cursors.insert(path, end);
                        }
                        for line in lines {
                            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else { continue };
                            let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_rfc3339).map_or(now, |t| t.as_unix_f64());
                            batch.push((at, room.clone(), row));
                        }
                    }
                    Ok(None) => {}
                    Err(why) => {
                        drop(guard);
                        hold(&self.state).last_err = Some(why.clone());
                        return Outcome::Failed(why);
                    }
                }
            }
        }
        batch.sort_by(|a, b| a.0.total_cmp(&b.0));
        let chat_settings = (!batch.is_empty()).then(|| fleetd_chat::settings::Settings::new(&self.root));
        let law = chat_settings.as_ref().map(fleetd_chat::needs_act::Law::of);
        // Load seat roster lazily only when an addressee actually replies to an open ask (avoids reading
        // every seat record file on steady-state chat wakeups; releases `self.state` before calling `self.seats`).
        let mut roster: Option<Vec<String>> = None;
        let mut state = hold(&self.state);
        state.last_err = None;
        if !next_cursors.is_empty() {
            state.cursors.extend(next_cursors);
        }
        let first_pass = !state.seeded;
        let mut cold_outbound: Vec<ColdOutbound> = Vec::new();
        let mut moved = false;
        let repo = self.repo.as_deref();
        // Per-pass memo of targeted `--points-at` ref-tip checks, populated only for ask candidates
        // or SHA-carrying replies that actually match an open ask for `(frm, to)`.
        let mut tip_cache: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
        for (at, room, row) in batch {
            let (Some(rid), Some(frm)) = (row.get("id").and_then(Value::as_str), row.get("from").and_then(Value::as_str)) else {
                continue;
            };
            state.last_post.insert(frm.to_lowercase(), (at, Some(room.clone())));
            if let Some(closes) = row.get("closes").and_then(Value::as_object) {
                if frm.trim().eq_ignore_ascii_case("ask-close") {
                    if let (Some(ask), Some(by)) = (
                        closes.get("ask").and_then(Value::as_str),
                        closes.get("by").and_then(Value::as_str),
                    ) {
                        let by_low = by.trim().to_lowercase();
                        let fresh = state.outbound.get_mut(ask).is_some_and(|ob| {
                            ob.to.contains(&by_low) && ob.answered.insert(by_low.clone())
                        });
                        if fresh && !first_pass {
                            ctx.emit_at(
                                "outbound.answered",
                                &format!("outbound-answer/{ask}/{by_low}"),
                                json!({"ask": ask, "by": by_low, "row": rid}),
                                at_time(at),
                            );
                            moved = true;
                        }
                    }
                }
                continue;
            }
            if row.get("foreign").is_some_and(|v| !v.is_null()) {
                continue;
            }
            if at < now - back_s {
                continue;
            }
            let text = row.get("text").and_then(Value::as_str).unwrap_or("");
            let to = addressees(&row, frm, text);
            let head = text.split('\n').next().unwrap_or("");
            if let Some(law) = law.as_ref() {
                let not_meta = !crate::owner::truthy(row.get("react"))
                    && !crate::owner::truthy(row.get("ack"))
                    && !crate::owner::truthy(row.get("ambient"));
                if not_meta
                    && !fleetd_chat::needs_act::sender_is_machine(&row)
                    && fleetd_chat::address::declared_act(text)
                    && !state.outbound.contains_key(rid)
                {
                    let out_to = crate::books::act_recipients(&row, law);
                    if !out_to.is_empty() {
                        let is_dm = room.starts_with("dm/") || crate::owner::truthy(row.get("dm"));
                        let room_name = room.strip_prefix("dm/").unwrap_or(&room).to_owned();
                        let head_clip: String = head.chars().take(160).collect();
                        let due = row.get("due").and_then(Value::as_f64).filter(|d| d.is_finite());
                        let mut payload = Map::new();
                        payload.insert("id".into(), json!(rid));
                        payload.insert("from".into(), json!(frm));
                        payload.insert("room".into(), json!(room_name));
                        payload.insert("dm".into(), json!(is_dm));
                        payload.insert("head".into(), json!(head_clip));
                        payload.insert("due".into(), json!(due));
                        if first_pass {
                            cold_outbound.push(ColdOutbound {
                                id: rid.to_owned(),
                                at,
                                to: out_to.clone(),
                                payload,
                            });
                        } else {
                            payload.insert("to".into(), json!(out_to));
                            ctx.emit_at(
                                "outbound.asked",
                                &format!("outbound/{rid}"),
                                Value::Object(payload),
                                at_time(at),
                            );
                            moved = true;
                        }
                        state.outbound.insert(
                            rid.to_owned(),
                            OutboundTrack {
                                from_low: frm.to_lowercase(),
                                to: out_to.into_iter().collect(),
                                answered: BTreeSet::new(),
                                room: room.clone(),
                                dm: is_dm,
                                at,
                            },
                        );
                    }
                }
            }
            let ask_candidate = !to.is_empty() && !asks_nothing(head) && names_its_class(text) && !state.asks.contains_key(rid);
            let pushed_tip = ask_candidate
                && repo.is_some_and(|r| names_a_ref_tip(text, r, &mut tip_cache));
            if ask_candidate && !pushed_tip {
                let lanes = lanes_named(text);
                let rec = AskRecord {
                    id: rid.to_owned(),
                    from: frm.to_owned(),
                    to: to.clone(),
                    via: Vec::new(),
                    lanes: lanes.clone(),
                    room: Some(room.clone()),
                    at,
                    state: OPEN.to_owned(),
                    by: None,
                    closed_at: None,
                    rebound: false,
                    decliner: None,
                };
                state.asks.insert(rid.to_owned(), rec);
                ctx.emit_at("ask.posted", &format!("ask/{rid}"), json!({"id": rid, "from": frm, "to": to, "lanes": lanes}), at_time(at));
                moved = true;
            }
            let reply_to = row.get("reply_to").and_then(Value::as_str);
            let (named_ids, mut shas) = extract_row_ids_and_shas(text, rid, reply_to, &state.asks);
            let frm_low = frm.to_lowercase();
            let mut explicit_ids = named_ids.clone();
            match row.get("ack") {
                Some(Value::String(s)) if !s.is_empty() => {
                    explicit_ids.insert(s.clone());
                }
                Some(Value::Array(arr)) => {
                    for s in arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                        explicit_ids.insert(s.to_owned());
                    }
                }
                _ => {}
            }
            let is_react = crate::owner::truthy(row.get("react"));
            let dm_to = row.get("dm").and_then(Value::as_str).map(str::to_lowercase);
            let answered_aids: Vec<String> = state
                .outbound
                .iter()
                .filter(|(aid, ob)| {
                    aid.as_str() != rid
                        && at >= ob.at
                        && ob.to.contains(&frm_low)
                        && !ob.answered.contains(&frm_low)
                        && (explicit_ids.contains(aid.as_str())
                            || (!is_react
                                && (to.iter().any(|t| t == &ob.from_low)
                                    || dm_to.as_deref() == Some(ob.from_low.as_str()))
                                && (ob.room == room || dm_to.as_deref() == Some(ob.from_low.as_str()) || ob.dm)))
                })
                .map(|(aid, _)| aid.clone())
                .collect();
            for aid in answered_aids {
                if let Some(ob) = state.outbound.get_mut(&aid) {
                    if ob.answered.insert(frm_low.clone()) && !first_pass {
                        ctx.emit_at(
                            "outbound.answered",
                            &format!("outbound-answer/{aid}/{frm_low}"),
                            json!({"ask": aid, "by": frm_low, "row": rid}),
                            at_time(at),
                        );
                        moved = true;
                    }
                }
            }
            let mut hit: Vec<String> = state
                .asks
                .values()
                .filter(|r| {
                    r.state == OPEN
                        && r.id != rid
                        && (named_ids.contains(&r.id) || r.lanes.iter().any(|(_, n)| text.contains(n.as_str())))
                })
                .map(|r| r.id.clone())
                .collect();
            let mut reply_lane: Option<String> = None;
            if hit.is_empty() {
                if let Some(oldest) = state
                    .asks
                    .values()
                    .filter(|r| r.state == OPEN && r.lanes.is_empty() && r.to.iter().any(|t| t == frm) && to.iter().any(|t| t == &r.from))
                    .min_by(|a, b| a.at.total_cmp(&b.at))
                {
                    hit.push(oldest.id.clone());
                }
            }
            if hit.is_empty() && !shas.is_empty() {
                let text_lanes = lanes_named(text);
                if let Some((_, lname)) = text_lanes.first() {
                    if let Some(oldest) = state
                        .asks
                        .values()
                        .filter(|r| r.state == OPEN && r.room.as_deref() == Some(room.as_str()) && at >= r.at && r.to.iter().any(|t| t == frm) && to.iter().any(|t| t == &r.from))
                        .min_by(|a, b| a.at.total_cmp(&b.at))
                    {
                        hit.push(oldest.id.clone());
                        reply_lane = Some(lname.clone());
                    } else if let Some(oldest) = state
                        .asks
                        .values()
                        .filter(|r| r.state == OPEN && at >= r.at && r.via.iter().any(|t| t == frm) && to.iter().any(|t| t == &r.from))
                        .min_by(|a, b| a.at.total_cmp(&b.at))
                    {
                        hit.push(oldest.id.clone());
                        reply_lane = Some(lname.clone());
                    }
                }
            }
            if hit.is_empty() && !shas.is_empty() {
                if let Some(r) = repo {
                    let pair_ask = state
                        .asks
                        .values()
                        .filter(|q| {
                            q.state == OPEN
                                && q.room.as_deref() == Some(room.as_str())
                                && at >= q.at
                                && q.to.iter().any(|t| t == frm)
                                && to.iter().any(|t| t == &q.from)
                        })
                        .min_by(|a, b| a.at.total_cmp(&b.at))
                        .or_else(|| {
                            state
                                .asks
                                .values()
                                .filter(|q| q.state == OPEN && at >= q.at && q.via.iter().any(|t| t == frm) && to.iter().any(|t| t == &q.from))
                                .min_by(|a, b| a.at.total_cmp(&b.at))
                        })
                        .map(|q| q.id.clone());
                    if let Some(oldest_id) = pair_ask {
                        if let Some((idx, (_, rname))) = shas
                            .iter()
                            .enumerate()
                            .find_map(|(i, s)| ref_tip_lookup(r, s, &mut tip_cache).map(|t| (i, t)))
                        {
                            if idx > 0 {
                                shas.swap(0, idx);
                            }
                            reply_lane = Some(rname);
                            hit.push(oldest_id);
                        }
                    }
                }
            }
            if !hit.is_empty() {
                let words = lower_words(text);
                let decline = words.iter().any(|w| knobs.decline_words.contains(w));
                let ruling = words.iter().any(|w| knobs.ruling_words.contains(w));
                let rebound = decline && is_rebound(text);
                if !shas.is_empty() || decline || ruling {
                    for aid in &hit {
                        if let Some(rec) = state.asks.get_mut(aid) {
                            let participant = rec.to.iter().any(|t| t == frm) || rec.via.iter().any(|t| t == frm);
                            if rec.state == OPEN && participant && at >= rec.at {
                                if let Some(sha) = shas.first() {
                                    let short = super::short12(sha);
                                    let on = reply_lane.as_deref().map_or_else(String::new, |l| format!(" on {l}"));
                                    rec.state = MET.to_owned();
                                    rec.by = Some(format!("@{frm} replied {rid} naming {short}{on}"));
                                } else if ruling {
                                    rec.state = MET.to_owned();
                                    rec.by = Some(format!("@{frm} ruled on it in {rid}"));
                                } else if decline {
                                    rec.state = DECLINED.to_owned();
                                    rec.by = Some(format!("@{frm} declined it in {rid}"));
                                    rec.rebound = rebound;
                                    rec.decliner = Some(frm.to_owned());
                                }
                                rec.closed_at = Some(at);
                                moved = true;
                            } else if rec.state == DECLINED && !rec.rebound && rec.decliner.as_deref() == Some(frm) && is_rebound(text) {
                                rec.rebound = true;
                                moved = true;
                            }
                        }
                    }
                    ctx.emit_at("ask.reply", &format!("reply/{rid}"), json!({"id": rid, "from": frm, "asks": hit, "shas": shas, "decline": decline, "ruling": ruling, "rebound": rebound}), at_time(at));
                }
                for aid in &hit {
                    let needs_reroute = state
                        .asks
                        .get(aid)
                        .is_some_and(|rec| rec.state == OPEN && rec.to.iter().any(|t| t == frm) && at >= rec.at);
                    if !needs_reroute {
                        continue;
                    }
                    if roster.is_none() {
                        drop(state);
                        let read = self.seats.as_ref().map_or_else(|| Ok(Vec::new()), |f| f());
                        state = hold(&self.state);
                        roster = Some(read.unwrap_or_else(|why| {
                            state.last_err = Some(format!("whom {rid} hands its ask to is UNKNOWN: {why}"));
                            Vec::new()
                        }));
                    }
                    if let Some(rec) = state.asks.get_mut(aid) {
                        if rec.state == OPEN && rec.to.iter().any(|t| t == frm) && at >= rec.at {
                            let low = text.to_lowercase();
                            let fresh: Vec<String> = roster
                                .as_deref()
                                .unwrap_or(&[])
                                .iter()
                                .filter(|s| {
                                    let sl = s.to_lowercase();
                                    sl != frm.to_lowercase()
                                        && sl != rec.from.to_lowercase()
                                        && !rec.to.iter().any(|t| t.eq_ignore_ascii_case(s))
                                        && !rec.via.iter().any(|t| t.eq_ignore_ascii_case(s))
                                        && low.contains(&sl)
                                })
                                .cloned()
                                .collect();
                            if !fresh.is_empty() {
                                rec.via.extend(fresh.clone());
                                rec.via.sort();
                                rec.via.dedup();
                                ctx.emit_at("ask.rerouted", &format!("reroute/{aid}/{rid}"), json!({"id": aid, "seats": fresh}), at_time(at));
                                moved = true;
                            }
                        }
                    }
                }
            }
        }
        if first_pass {
            for ColdOutbound { id: rid, at, to: orig_to, mut payload } in cold_outbound {
                let still_open: Vec<String> = match state.outbound.get(&rid) {
                    Some(ob) => orig_to.into_iter().filter(|t| !ob.answered.contains(t)).collect(),
                    None => Vec::new(),
                };
                if !still_open.is_empty() {
                    payload.insert("to".into(), json!(still_open));
                    ctx.emit_at(
                        "outbound.asked",
                        &format!("outbound/{rid}"),
                        Value::Object(payload),
                        at_time(at),
                    );
                    moved = true;
                }
            }
            state.seeded = true;
        }
        let asks_cut = now - RETAIN_HORIZONS * knobs.horizon_s;
        // First-commit discharge reads this map, not the files. If an obligation falls
        // inside this beat, a reply on the last dir wake must not wait behind its remedy.
        self.next_scan = ctx.now.checked_add(BEAT);
        state.asks.retain(|_, r| {
            let due = r.at + self.window_s;
            if r.state == OPEN && now <= due && due <= now + BEAT.as_secs_f64() {
                self.next_scan = None;
            }
            r.at >= asks_cut
        });
        let outbound_cut = now - RETAIN_HORIZONS * knobs.outbound_horizon_s;
        state.outbound.retain(|_, r| r.at >= outbound_cut);
        if let Some(why) = &state.last_err {
            return Outcome::Failed(why.clone());
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// The bound on one asks git read: the resident duties' 30 s (rowclock's `GIT_TIMEOUT`, lanefill's and
/// liveseen's inline bound). The raw `Command` this replaces had none.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// One git read in `repo` through `crate::git::Git`: bounded, routed through the thread's git-bin override
/// (`with_bin`, which the raw `Command` never saw) and the repository's own files where they answer. The env
/// is the raw call's — no user config, no optional locks — and a stdin of none, as `Stdio::null()` was.
fn git_call(repo: &Path, args: &[&str]) -> crate::git::Ran {
    crate::git::Git { timeout: GIT_TIMEOUT }.call(repo, args, crate::git::How {
        read: true,
        env: &[("GIT_CONFIG_GLOBAL", "/dev/null")],
        ..crate::git::How::default()
    })
}

fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let ran = git_call(repo, args);
    ran.ok().then_some(ran.out)
}

/// git's exit code for one read (`merge-base --is-ancestor` answers 0/1), None when git did not run or was
/// stopped at the bound (Ran's -1, where a signal's `ExitStatus::code` gave None and no bound existed).
fn git_code(repo: &Path, args: &[&str]) -> Option<i32> {
    let code = git_call(repo, args).code;
    (code >= 0).then_some(code)
}

fn reflog_first_commit_after(path: &Path, ask_at: f64) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (old_sha, new_sha) = (parts.next()?, parts.next()?);
        // A ref's birth (`branch: Created from ...`, its old sha all zeros) points at a commit made before the ask: it is
        // no commit on the lane, so the first entry that moves the ref meets the ask.
        if new_sha.len() < 7 || new_sha.bytes().all(|b| b == b'0') || old_sha.bytes().all(|b| b == b'0') {
            continue;
        }
        if let Some(gt) = line.find('>') {
            if let Some(ts) = line[gt + 1..].split_whitespace().next().and_then(|t| t.parse::<f64>().ok()) {
                if ts >= ask_at {
                    return Some(new_sha.to_owned());
                }
            }
        }
    }
    None
}

struct AskLanes {
    state: Arc<Mutex<AsksState>>,
    repo: PathBuf,
    root: PathBuf,
}

impl Body for AskLanes {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let knobs = Knobs::of(&values(&self.root));
        ctx.wake_in(super::safe_duration(knobs.look_s));
        let todo: Vec<(String, f64, Vec<LaneSpec>)> = {
            let guard = hold(&self.state);
            open_asks(&guard, now, knobs.horizon_s, None)
                .into_iter()
                .filter(|r| !r.lanes.is_empty())
                .map(|r| (r.id.clone(), r.at, r.lanes.clone()))
                .collect()
        };
        if todo.is_empty() {
            return Outcome::Unchanged;
        }
        let Some(common) = git_out(&self.repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else {
            return Outcome::Unchanged;
        };
        let common = PathBuf::from(common);
        let mut moved = false;
        for (aid, ask_at, lanes) in todo {
            for (kind, name) in lanes {
                if !safe_rel_lane(&name) {
                    continue;
                }
                let log_path = if kind == "branch" {
                    common.join("logs/refs/heads").join(&name)
                } else {
                    common.join("worktrees").join(&name).join("logs/HEAD")
                };
                if let Some(sha) = reflog_first_commit_after(&log_path, ask_at) {
                    let short = super::short12(&sha);
                    let mut guard = hold(&self.state);
                    if let Some(rec) = guard.asks.get_mut(&aid) {
                        if rec.state == OPEN {
                            rec.state = MET.to_owned();
                            rec.by = Some(format!("commit {short} on {name}"));
                            rec.closed_at = Some(now);
                            ctx.emit("ask.committed", &format!("commit/{aid}/{short}"), json!({"ask": aid, "sha": sha, "lane": name}));
                            moved = true;
                        }
                    }
                    break;
                }
            }
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

struct AskLanded {
    state: Arc<Mutex<AsksState>>,
    repo: PathBuf,
    root: PathBuf,
}

impl Body for AskLanded {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let knobs = Knobs::of(&values(&self.root));
        ctx.wake_in(super::safe_duration(knobs.look_s));
        let todo: Vec<(String, Vec<(String, String)>)> = {
            let guard = hold(&self.state);
            open_asks(&guard, now, knobs.horizon_s, None)
                .into_iter()
                .filter(|r| r.lanes.iter().any(|(k, _)| k == "branch"))
                .map(|r| (r.id.clone(), r.lanes.clone()))
                .collect()
        };
        if todo.is_empty() {
            return Outcome::Unchanged;
        }
        // The trunk and each lane tip resolve from the repository's files first (goal/12): an open ask
        // re-asked the same (tip, trunk) pair every look_s, and a tip that has not moved answers identically —
        // `is_ancestor` keeps the verdict by the two commit ids, so only a moved tip or a new trunk re-asks git.
        // A ref the file reader declines falls back to the rev-parse it replaces.
        let trunk = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&self.repo, "origin/main")
            .filter(|s| !s.is_empty())
            .or_else(|| git_out(&self.repo, &["rev-parse", "--verify", "origin/main"]).filter(|s| !s.is_empty()));
        let Some(trunk) = trunk else {
            return Outcome::Unchanged;
        };
        let mut moved = false;
        for (aid, lanes) in todo {
            for (kind, name) in lanes {
                if kind != "branch" {
                    continue;
                }
                let tip = ["refs/heads/", "refs/remotes/origin/"]
                    .iter()
                    .find_map(|pre| fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&self.repo, &format!("{pre}{name}")))
                    .or_else(|| {
                        git_out(&self.repo, &["rev-parse", "--verify", &format!("refs/heads/{name}")])
                            .or_else(|| git_out(&self.repo, &["rev-parse", "--verify", &format!("refs/remotes/origin/{name}")]))
                    });
                let Some(tip) = tip.filter(|t| !t.is_empty() && t != &trunk) else { continue };
                let ancestor = fleetd_infra::revlist_cache::is_ancestor(&self.repo, &tip, &trunk, || {
                    match git_code(&self.repo, &["merge-base", "--is-ancestor", tip.as_str(), trunk.as_str()]) {
                        Some(0) => Ok(true),
                        Some(1) => Ok(false),
                        _ => Err(()),
                    }
                });
                if !matches!(ancestor, Ok(true)) {
                    continue;
                }
                let short = super::short12(&tip);
                let mut guard = hold(&self.state);
                if let Some(rec) = guard.asks.get_mut(&aid) {
                    if rec.state == OPEN {
                        rec.state = MET.to_owned();
                        rec.by = Some(format!("landed {short} on {name}"));
                        rec.closed_at = Some(now);
                        ctx.emit("ask.landed", &format!("landed/{aid}/{short}"), json!({"ask": aid, "sha": tip, "lane": name}));
                        moved = true;
                    }
                }
                break;
            }
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

struct SubFirstCommit {
    state: Arc<Mutex<AsksState>>,
    opener: Opener,
    root: PathBuf,
    window_s: f64,
}

impl Body for SubFirstCommit {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let knobs = Knobs::of(&values(&self.root));
        let due: Vec<AskRecord> = {
            let guard = hold(&self.state);
            open_asks(&guard, now, knobs.horizon_s, None).into_iter().cloned().collect()
        };
        let mut failed = Vec::new();
        for r in due {
            let aid = r.id.clone();
            let state = Arc::clone(&self.state);
            let deadline = r.at + self.window_s;
            let late_read = now - deadline > 2.0 * knobs.poll_s;
            let to_str = r.to.iter().map(|t| format!("@{t}")).collect::<Vec<_>>().join(",");
            let ob = Obligation {
                id: format!("first-commit/{aid}"),
                owner: r.from.clone(),
                deadline: at_time(deadline),
                remedy: REMEDY_WAKE.into(),
                args: json!({
                    "seat": r.from, "ask": aid, "to": r.to,
                    "lanes": r.lanes.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
                    "at": r.at, "late_read": late_read, "window_min": (self.window_s / 60.0) as i64,
                }),
                why: format!("build ask {aid} to {to_str} at {}; met by a commit on its lane or a reply naming it with a sha", clock_hm(r.at)),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(SOURCE.into())],
                discharge: Box::new(move |_| {
                    let guard = hold(&state);
                    Ok(match guard.asks.get(&aid) {
                        None => Some("the ask left the record (older than twice bones.asks.horizon_hours)".into()),
                        Some(cur) if cur.state != OPEN => cur.by.clone().or_else(|| Some(cur.state.clone())),
                        Some(_) => None,
                    })
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{}: {e}", r.id));
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }
}

struct SubDeclineHandback {
    state: Arc<Mutex<AsksState>>,
    opener: Opener,
}

impl Body for SubDeclineHandback {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let due: Vec<AskRecord> = hold(&self.state)
            .asks
            .values()
            .filter(|r| r.state == DECLINED && !r.rebound && r.decliner.is_some())
            .cloned()
            .collect();
        let mut failed = Vec::new();
        for r in due {
            let aid = r.id.clone();
            let decliner = r.decliner.clone().unwrap_or_default();
            let state = Arc::clone(&self.state);
            let ob = Obligation {
                id: format!("decline-handback/{aid}"),
                owner: decliner.clone(),
                deadline: ctx.now,
                remedy: REMEDY_HANDBACK.into(),
                args: json!({"aid": aid, "decliner": decliner, "from": r.from, "to": r.to}),
                why: format!("{decliner} declined build ask {aid} without naming where its work went"),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(SOURCE.into())],
                discharge: Box::new(move |_| {
                    let guard = hold(&state);
                    Ok(match guard.asks.get(&aid) {
                        None => Some("the ask left the record (older than twice bones.asks.horizon_hours)".into()),
                        Some(cur) if cur.rebound => Some("handed back".into()),
                        Some(_) => None,
                    })
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{}: {e}", r.id));
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }
}

struct Query {
    reader: crate::books::BookReader,
}

impl Body for Query {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some((self.reader)(args))
    }
}

fn wake(tell: &Tell, b: &Breach) -> Answer {
    if b.args.get("late_read").and_then(Value::as_bool).unwrap_or(false) {
        return Answer::Done("not woken: read after its deadline (a start or a backfill); the pulse counts it".into());
    }
    let s = |k: &str| b.args.get(k).and_then(Value::as_str).unwrap_or("");
    let to = b.args.get("to").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(|t| format!("@{t}")).collect::<Vec<_>>().join(",")).unwrap_or_default();
    let lanes = b.args.get("lanes").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).filter(|l| !l.is_empty()).unwrap_or_else(|| "no lane named in it".into());
    let at = b.args.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let win = b.args.get("window_min").and_then(Value::as_i64).unwrap_or(30);
    let (seat, ask) = (s("seat"), s("ask"));
    let text = format!(
        "[ACT] @{seat} your build ask {ask} to {to} ({}) has no first commit after {win} min: no commit on {lanes} and no reply from {to} naming {ask} with a sha. Re-route it, build it yourself, or have {to} decline it in a reply naming {ask}. fleet q asks",
        clock_hm(at)
    );
    match tell(seat, &text, &format!("bones/ask/{ask}")) {
        Ok(()) => Answer::Done(format!("woke @{seat}")),
        Err(why) => Answer::Done(format!("wake undelivered: {why}")),
    }
}

fn handback(tell: &Tell, b: &Breach) -> Answer {
    let s = |k: &str| b.args.get(k).and_then(Value::as_str).unwrap_or("");
    let (decliner, aid) = (s("decliner"), s("aid"));
    let from = b.args.get("from").and_then(Value::as_str).filter(|x| !x.is_empty()).unwrap_or("a seat");
    let text = format!(
        "[ACT] @{decliner} you declined {from}'s build ask {aid}, and your reply named nowhere its work went: the row is still {from}'s and nobody is on it. Hand it back in that same reply — name the seat it goes to (or say you keep it) — so no row is stood down in silence. `fleet q asks`."
    );
    match tell(decliner, &text, &format!("bones/decline/{aid}")) {
        Ok(()) => Answer::Done(format!("told @{decliner} to hand it back")),
        Err(why) => Answer::Done(format!("told undelivered: {why}")),
    }
}

/// Mount `chat-asks`, `ask-lanes`, `ask-landed`, projection `asks`, and both subscriptions + remedies.
pub fn mount(bones: &Bones, binds: Binds) -> Result<Handle, String> {
    let state: Arc<Mutex<AsksState>> = Arc::default();
    let root = bones.state_root().to_path_buf();
    let knobs = Knobs::of(&values(&root));
    let window_s = binds.first_commit_min.map_or(knobs.window_s, |m| m.max(0.0) * 60.0);
    let tell_wake = Arc::clone(&binds.tell);
    bones.remedy(REMEDY_WAKE, true, Box::new(move |b: &Breach| wake(&tell_wake, b)))?;
    let tell_hb = binds.tell;
    bones.remedy(REMEDY_HANDBACK, true, Box::new(move |b: &Breach| handback(&tell_hb, b)))?;
    let asks_reader: crate::books::BookReader = {
        let (state, root) = (Arc::clone(&state), root.clone());
        Arc::new(move |args: &[String]| {
            query_state(&hold(&state), args, crate::clock::now(), &Knobs::of(&values(&root)))
        })
    };
    crate::books::register(bones.state_root(), "asks", &asks_reader);
    bones.project(
        "asks",
        8,
        Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: "build asks to another seat and whether each has its first commit [--seat S] [--all]".into(),
            body: Box::new(Query { reader: asks_reader }),
        },
    )?;
    bones.mount(
        SUB_FIRST_COMMIT,
        Mount {
            inputs: vec![Input::Job(SOURCE.into())],
            due_in: None,
            at_start: false,
            doc: "each open build ask opens first-commit/<id> on its asker".into(),
            body: Box::new(SubFirstCommit { state: Arc::clone(&state), opener: bones.opener(), root: root.clone(), window_s }),
        },
    )?;
    bones.mount(
        SUB_DECLINE_HANDBACK,
        Mount {
            inputs: vec![Input::Job(SOURCE.into())],
            due_in: None,
            at_start: false,
            doc: "each declined build ask without a hand-back opens decline-handback/<id> on its decliner".into(),
            body: Box::new(SubDeclineHandback { state: Arc::clone(&state), opener: bones.opener() }),
        },
    )?;
    let look = super::safe_duration(knobs.look_s);
    if let Some(repo) = binds.repo.clone() {
        bones.mount(
            TICK_LANES,
            Mount {
                inputs: Vec::new(),
                due_in: Some(look),
                at_start: false,
                doc: "checks open build asks' named lane reflogs for a first commit".into(),
                body: Box::new(AskLanes { state: Arc::clone(&state), repo: repo.clone(), root: root.clone() }),
            },
        )?;
        bones.mount(
            TICK_LANDED,
            Mount {
                inputs: Vec::new(),
                due_in: Some(look),
                at_start: false,
                doc: "checks open build asks' named branches for trunk ancestry".into(),
                body: Box::new(AskLanded { state: Arc::clone(&state), repo, root: root.clone() }),
            },
        )?;
    }
    let inputs = vec![Input::Dir(binds.chat_dir.clone()), Input::Dir(binds.chat_dir.join("dm"))];
    bones.mount(
        SOURCE,
        Mount {
            inputs,
            due_in: None,
            at_start: true,
            doc: "chat rooms read past per-room cursors for build asks, replies and senders' last posts".into(),
            body: Box::new(ChatAsks {
                state: Arc::clone(&state), chat_dir: binds.chat_dir, repo: binds.repo, root: root.clone(),
                seats: binds.seats, window_s, next_scan: None,
            }),
        },
    )?;
    Ok(Handle { state, root })
}

#[cfg(test)]
mod security_tests {
    use super::lanes_named;

    #[test]
    fn lanes_named_refuses_path_traversal_and_leading_dash() {
        let got = lanes_named("check lane/../../../tmp/evil wt/../escape repo-wt/.. repo-wt/-dash lane/ok-1");
        assert_eq!(got, vec![("branch".to_owned(), "lane/ok-1".to_owned())]);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn burst_scans_on_fixed_beats_then_reads_the_silent_tail() {
        // Borrow a real clock context but drive the burst in virtual time. No watched inputs:
        // only the source's own wake_in can bring the final write to the reader.
        struct Burst(ChatAsks, std::sync::mpsc::Sender<(String, Vec<u64>)>);
        impl Body for Burst {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                use std::io::Write;
                let source = &mut self.0;
                let room = source.chat_dir.join("room.jsonl");
                let trigger = ctx.trigger.clone();
                let mut seen = Vec::new();
                if trigger == "start" {
                    let start = ctx.now;
                    let mut file = fs::File::create(&room).unwrap();
                    for n in 0..300 {
                        writeln!(file, "{}", json!({"from": "lead", "id": n.to_string()})).unwrap();
                        ctx.now = start + Duration::from_millis(n * 10);
                        if n != 0 {
                            ctx.trigger = "dir:chat".into();
                        }
                        source.run(ctx);
                        if hold(&source.state).cursors[&room].2 == file.metadata().unwrap().len() {
                            seen.push(n);
                        }
                    }
                } else {
                    source.run(ctx);
                    if hold(&source.state).cursors[&room].2 == fs::metadata(&room).unwrap().len() {
                        seen.push(299);
                    }
                    // Explicit refresh inside the beat opens an ask due in 500 ms.
                    let mut file = OpenOptions::new().append(true).open(room).unwrap();
                    writeln!(file, "{}", json!({"from":"lead", "id":"aaaaaaaaaaaa", "dm":"builder",
                        "text":"CLASS: cure CURE: check lane/beat"})).unwrap();
                    ctx.trigger = "asked".into();
                    source.run(ctx);
                    assert_eq!(hold(&source.state).asks["aaaaaaaaaaaa"].state, OPEN);
                    writeln!(file, "{}", json!({"from":"builder", "id":"bbbbbbbbbbbb",
                        "text":"@lead first commit deadbeef1234 on lane/beat"})).unwrap();
                    ctx.now += Duration::from_millis(499);
                    ctx.trigger = "dir:chat".into();
                    source.run(ctx);
                    assert_eq!(hold(&source.state).asks["aaaaaaaaaaaa"].state, MET);
                }
                self.1.send((trigger, seen)).unwrap();
                Outcome::Unchanged
            }
        }
        let root = std::env::temp_dir().join(format!("g5-asks-burst-{}", std::process::id()));
        let chat_dir = root.join("chat");
        fs::create_dir_all(&chat_dir).unwrap();
        let bones = Bones::start(&root).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let source = ChatAsks {
            state: Arc::default(), chat_dir, repo: None, root: root.clone(), seats: None,
            window_s: 0.5, next_scan: None,
        };
        bones.mount(SOURCE, Mount {
            inputs: vec![], due_in: None, at_start: true, doc: "synthetic burst".into(),
            body: Box::new(Burst(source, tx)),
        }).unwrap();
        let burst = rx.recv_timeout(crate::testwait::patience()).unwrap();
        let tail = rx.recv_timeout(crate::testwait::patience());
        bones.stop();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(burst, ("start".into(), vec![0, 100, 200]));
        assert_eq!(tail.unwrap(), ("deadline".into(), vec![299]));
    }

    #[test]
    fn at_time_handles_non_finite_and_overflow_epochs() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, 1e19, 1e30] {
            let _ = at_time(bad);
        }
    }

    #[test]
    fn mount_handles_extreme_look_s_setting() {
        let dir = std::env::temp_dir().join(format!("g5-asks-mount-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let bones = Bones::start(&dir).unwrap();
        let binds = Binds {
            chat_dir: dir.join("chat"),
            repo: None,
            seats: None,
            tell: Arc::new(|_, _, _| Ok(())),
            first_commit_min: None,
        };
        let err = mount(&bones, binds).err();
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.is_none(), "mount must not fail or panic: {err:?}");
    }

    #[test]
    fn ask_lanes_handles_multibyte_utf8_reflog_sha() {
        let dir = std::env::temp_dir().join(format!("g5-asks-utf8-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let ran = crate::git::Git { timeout: GIT_TIMEOUT }.call(
            &repo,
            &["init", "-q", "-b", "main"],
            crate::git::How { env: &[("GIT_CONFIG_GLOBAL", "/dev/null")], ..crate::git::How::default() },
        );
        assert!(ran.ok(), "git init failed: {}", ran.err);

        let now = crate::clock::now();
        let ts = crate::clock::iso(now);
        let ask = json!({
            "id": "ask000000001",
            "from": "asker",
            "dm": "builder",
            "ts": ts,
            "text": "CLASS: cure CURE check lane/utf8-test",
        });
        std::fs::write(chat.join("room.jsonl"), format!("{ask}\n")).unwrap();
        let reflog_path = repo.join(".git/logs/refs/heads/lane/utf8-test");
        std::fs::create_dir_all(reflog_path.parent().unwrap()).unwrap();
        let future_ts = (now + 60.0) as i64;
        std::fs::write(
            &reflog_path,
            format!("0000000000000000000000000000000000000000 aaaaaaaéééééé Dev <dev@example.com> {future_ts} +0000\tcommit: utf8\n"),
        )
        .unwrap();

        let bones = Bones::start(&dir).unwrap();
        let binds = Binds {
            chat_dir: chat,
            repo: Some(repo),
            seats: None,
            tell: Arc::new(|_, _, _| Ok(())),
            first_commit_min: None,
        };
        let _handle = mount(&bones, binds).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(SOURCE).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        bones.ask(TICK_LANES).unwrap();
        while bones.job(TICK_LANES).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let job = bones.job(TICK_LANES).unwrap();
        let outcome = job.last.as_ref().map(|r| r.outcome.text());
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !matches!(job.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "AskLanes must not panic on multibyte UTF-8 reflog sha: {outcome:?}"
        );
    }
}
