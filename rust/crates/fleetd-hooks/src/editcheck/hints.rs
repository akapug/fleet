use super::*;
use super::deliver::owe_parent;
use crate::twice::Told;

pub(super) const CHECKED_LEDGER_DIR: &str = "editcheck-checked";
const CHECKED_LEDGER_LOCK: &str = "editcheck-checked.lock";
const CHECKED_LEDGER_CAPPED: &str = "editcheck-checked-capped";
/// Daily append-only checked-edit ledger limits (14-day retention by filename, 16 MiB/day cap).
const CHECKED_LEDGER_KEEP_DAYS: i64 = 14;
const CHECKED_LEDGER_DAY_MAX_BYTES: u64 = 64 << 20;
/// The most other-lane rows one clean check considers and diffs, so a busy ledger never stacks git calls inside an edit check.
const OTHER_LANE_MAX: usize = 8;

/// A stopped text an earlier daemon left in the day files.
pub(super) struct Lost {
    pub(super) seat: String,
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    pub(super) at: u64,
    /// Asks the text already had after its first stop.
    pub(super) spent: usize,
}

pub(super) fn spent_woken(spent: usize) -> BTreeSet<PathBuf> {
    (0..spent.min(WOKEN_MAX)).map(|n| PathBuf::from(n.to_string())).collect()
}

/// The texts whose newest judged or stopped row, of yesterday's and today's day files, says the compiler stopped short of them.
pub(super) fn lost_rows(global_dir: &Path) -> Vec<Lost> {
    let dir = global_dir.join(".state").join(CHECKED_LEDGER_DIR);
    let today = (now_epoch().max(0.0) as i64).div_euclid(86_400);
    let mut newest: HashMap<(String, String), Option<Lost>> = HashMap::new();
    for day in [today - 1, today] {
        // fail-open-allow: no day file or an unread one owes nobody an ask; the next edit checks its file as ever
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{}.jsonl", checked_day_str(day)))) else { continue };
        for row in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            let (Some(seat), Some(path)) = (row["seat"].as_str(), row["path"].as_str()) else { continue };
            let slot = newest.entry((seat.to_string(), path.to_string())).or_default();
            let stopped = row["reason"].as_str().is_some_and(|r| r.contains(STOPPED_GAP));
            let sha = row["sha256"].as_str();
            if stopped {
                *slot = sha.map(|sha256| Lost {
                    seat: seat.to_string(),
                    path: PathBuf::from(path),
                    sha256: sha256.to_string(),
                    at: row["at"].as_u64().unwrap_or(0),
                    spent: slot.as_ref().filter(|b| b.sha256 == sha256).map_or(0, |b| b.spent + 1),
                });
            } else if matches!(row["outcome"].as_str(), Some("clean" | "errors"))
                || slot.as_ref().is_some_and(|b| Some(b.sha256.as_str()) != sha)
            {
                *slot = None;
            }
        }
    }
    newest.into_values().flatten().collect()
}

pub(super) fn is_build_rs(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("build.rs")
}

/// Rows of yesterday's and today's ledger at most `window` old whose seat edited a file in another checkout of the
/// same repository that still differs from origin/main: the other hand of a file two lanes both write. One git call
/// per row that matched the checkout test, only for that row.
/// The other-lane rows of `path` worth a note: rows at most `window` old of ANOTHER seat, in ANOTHER checkout of the
/// same repository, at the SAME relative path below its top, whose file still differs from origin/main there (only a
/// `git diff --quiet` exit code of 1 counts; a timeout or error is not "differs"). Capped at [`OTHER_LANE_MAX`] so a
/// busy ledger never stacks git calls inside one edit check. Returns `(seat, path, at, branch)`.
pub(super) fn other_lane_rows(global_dir: &Path, snap: &Snap, path: &Path, window: u64) -> Vec<(String, PathBuf, u64, String)> {
    let dir = global_dir.join(".state").join(CHECKED_LEDGER_DIR);
    let today = (now_epoch().max(0.0) as i64).div_euclid(86_400);
    let now = now_epoch().max(0.0) as u64;
    let Some(own_top) = raw_checkout(path) else { return Vec::new() };
    let Some(own_rel) = path.strip_prefix(own_top).ok() else { return Vec::new() };
    let common = crate::facts::git::find_git_dir(own_top.to_str().unwrap_or(""))
        .map(|gitdir| crate::facts::git::git_common_dir(&gitdir));
    let Some(common) = common else { return Vec::new() };
    let mut rows = Vec::new();
    for day in [today - 1, today] {
        // fail-open-allow: no day file or an unread one owes nobody an ask
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{}.jsonl", checked_day_str(day)))) else { continue };
        for row in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            if rows.len() >= OTHER_LANE_MAX {
                break;
            }
            let (Some(seat), Some(row_path)) = (row["seat"].as_str(), row["path"].as_str()) else { continue };
            let at = row["at"].as_u64().unwrap_or(0);
            if at + window < now {
                continue;
            }
            // Skip own seat and own checkout before any git call.
            if seat == snap.seat.as_str() {
                continue;
            }
            let row_path_buf = PathBuf::from(row_path);
            let Some(top) = raw_checkout(&row_path_buf) else { continue };
            if top == own_top {
                continue;
            }
            let Some(rel) = row_path_buf.strip_prefix(top).ok() else { continue };
            if rel != own_rel {
                continue;
            }
            let Some(gitdir) = crate::facts::git::find_git_dir(top.to_str().unwrap_or("")) else { continue };
            if crate::facts::git::git_common_dir(&gitdir) != common {
                continue;
            }
            // One git call, only for a row that passed every test above: the file must still differ from origin/main.
            // git diff --quiet exits 0 when identical (landed) and 1 when it differs; a timeout, error or other code is
            // not "differs", so only exit code 1 keeps the row.
            let rel_str = rel.to_str().unwrap_or("");
            let Some((rc, _)) = crate::facts::git::run_git_bounded(top.to_str().unwrap_or(""), &["diff", "--quiet", "origin/main", "--", rel_str], 2.0) else { continue };
            if rc != 1 {
                continue;
            }
            let Some(branch) = crate::facts::git::head_branch(&gitdir) else { continue };
            rows.push((seat.to_string(), row_path_buf, at, branch));
        }
    }
    rows
}

pub(super) fn other_lane_note(global_dir: &Path, snap: &Snap, path: &Path, window: u64) {
    let canon = path.to_string_lossy().into_owned();
    let seen = load_hint_state(&snap.sd).seen;
    let text = text_of(path);
    for (seat, row_path, at, branch) in other_lane_rows(global_dir, snap, path, window) {
        let row_path_str = row_path.to_string_lossy();
        let words = format!("seat {seat} edited {row_path_str} on {branch} {} min ago", minutes_ago(now_epoch(), at as f64));
        let hint: Hint = (canon.clone(), 1, "lane".into(), words);
        // The subject is fixed (file and branch), never the minutes, so heard() dedups once per file and lane.
        let subject = format!("lane:{branch}");
        if heard(&seen, &hint, &subject) {
            continue;
        }
        append_hint(&snap.sd, &snap.seat, &hint, &subject, snap.content_sha256.as_deref(), text.as_deref().as_ref().and_then(|t| t.lines().next()));
        break;
    }
}

fn minutes_ago(now: f64, then: f64) -> u64 {
    (now - then).max(0.0).div_euclid(60.0) as u64
}

/// Lines of a file as they stood: found again where they moved to, gone once their text changed.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Block {
    first: String,
    lines: usize,
    sha256: String,
}

impl Block {
    /// Lines `from` to `to` of `text`, 1-based, without their indent.
    fn of(text: &str, from: usize, to: usize) -> Option<Self> {
        let count = to.checked_add(1)?.checked_sub(from)?;
        let lines: Vec<&str> = text.lines().skip(from.checked_sub(1)?).take(count).map(str::trim).collect();
        let whole = lines.len() == count && count > 0;
        whole.then(|| Self { first: lines[0].to_string(), lines: count, sha256: fleetd_infra::crypto::sha256_hex(lines.join("\n").as_bytes()) })
    }

    /// Where they begin in `text` now, nearest to `near`, skipping `skip` when given.
    fn at(&self, text: &str, near: usize, skip: Option<usize>) -> Option<usize> {
        if self.lines == 0 {
            return None;
        }
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                let from = idx + 1;
                if Some(from) == skip || *line != self.first {
                    return None;
                }
                let end = idx.checked_add(self.lines)?;
                let slice = lines.get(idx..end)?;
                (fleetd_infra::crypto::sha256_hex(slice.join("\n").as_bytes()) == self.sha256).then_some(from)
            })
            .min_by_key(|from| from.abs_diff(near))
    }
}

/// What a hint is about, by which a session hears it once: copied lines by the other file and their own text, wherever
/// they move; anything else by its words.
fn subject(hint: &Hint, text: &str) -> String {
    let copied = Told::read(&hint.3).and_then(|t| Some(format!("{} {}", t.there.path, Block::of(text, t.here.0, t.here.1)?.sha256)));
    copied.unwrap_or_else(|| hint.3.clone())
}

/// A hint that was found and not heard yet. It waits, for whoever found it may not say it twice, and goes out with the
/// next clean run of the file if what it names still stands.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Waiting {
    subject: String,
    hint: Hint,
    here: Block,
    /// The other end of a copy.
    there: Option<(PathBuf, Block)>,
}

impl Waiting {
    fn new(subject: String, hint: Hint, text: &str) -> Option<Self> {
        let Some(told) = Told::read(&hint.3) else {
            let line = hint.1 as usize;
            return Some(Self { subject, here: Block::of(text, line, line)?, hint, there: None });
        };
        let other = raw_checkout(Path::new(&hint.0))?.join(&told.there.path);
        let there = Block::of(&text_of(&other)?, told.there.from, told.there.to)?;
        Some(Self { subject, here: Block::of(text, told.here.0, told.here.1)?, hint, there: Some((other, there)) })
    }

    /// The hint with the line numbers of now, or None where either end is gone.
    fn now(&self, text: &str) -> Option<Hint> {
        let (file, line, kind, words) = &self.hint;
        let from = self.here.at(text, *line as usize, None)?;
        let mut words = words.clone();
        if let Some((other, block)) = &self.there {
            let mut told = Told::read(&words)?;
            let other_text;
            let there = if other == Path::new(file) {
                block.at(text, told.there.from, Some(from))?
            } else {
                other_text = text_of(other)?;
                block.at(&other_text, told.there.from, None)?
            };
            told.here = (from, from + self.here.lines - 1);
            (told.there.from, told.there.to) = (there, there + block.lines - 1);
            words = told.words();
        }
        Some((file.clone(), from as u64, kind.clone(), words))
    }
}

fn hint_allowed(snap: &Snap, path: &Path, kind: &str) -> bool {
    snap.knobs.hint_kinds.contains(kind) && !(kind == "twin" && is_build_rs(path))
}

/// The hints of one run that may be told of `path`, each with its subject: of an allowed kind, not told yet, and no copy in
/// a `build.rs`.
fn tellable(snap: &Snap, seen: &[Heard], found: &[Hint], path: &Path, root: &Path, text: &str) -> Vec<(String, Hint)> {
    let canon = path.to_string_lossy();
    let own = found.iter().filter(|(file, _, kind, _)| hint_allowed(snap, path, kind) && names_file(file, path, root));
    own.map(|(_, line, kind, words)| (canon.to_string(), *line, kind.clone(), words.clone()))
        .map(|hint| (subject(&hint, text), hint))
        .filter(|(subject, hint)| !heard(seen, hint, subject))
        .collect()
}

pub(super) fn heard(seen: &[Heard], (file, _, kind, words): &Hint, subject: &str) -> bool {
    seen.iter().any(|(f, k, what)| f == file && k == kind && (what == subject || what == words))
}

/// A run that did not end clean tells no hint: what it found waits.
pub(super) fn keep_hints(snap: &Snap, found: &[Hint], path: &Path, root: &Path) {
    let Some(text) = (!found.is_empty()).then(|| text_of(path)).flatten() else { return };
    let new: Vec<Waiting> = tellable(snap, &load_hint_state(&snap.sd).seen, found, path, root, &text)
        .into_iter()
        .filter_map(|(subject, hint)| Waiting::new(subject, hint, &text))
        .collect();
    if new.is_empty() {
        return;
    }
    rewrite_hint_state(&snap.sd, |state| {
        state.waiting.retain(|old| !new.iter().any(|w| (&w.hint.0, &w.subject) == (&old.hint.0, &old.subject)));
        state.wait(new);
        true
    });
}

/// A clean run of `path` tells one hint: one that waited, for nothing may find it again, before one it found itself. The
/// told one waits on until it is heard. Answers all there was to tell, the told one first.
pub(super) fn tell_hint(snap: &Snap, found: &[Hint], path: &Path, root: &Path, sha256: Option<&str>) -> Vec<Hint> {
    let HintState { seen, mut waiting, .. } = load_hint_state(&snap.sd);
    let canon = path.to_string_lossy();
    waiting.retain(|w| w.hint.0 == canon);
    if waiting.is_empty() && found.is_empty() {
        return Vec::new();
    }
    let Some(text) = text_of(path) else { return Vec::new() };
    let own = tellable(snap, &seen, found, path, root, &text);
    let before = waiting.len();
    let mut all: Vec<(String, Hint)> = Vec::new();
    waiting.retain(|w| {
        if !hint_allowed(snap, path, &w.hint.2) {
            return false;
        }
        let again = heard(&seen, &w.hint, &w.subject) || own.iter().any(|(subject, _)| *subject == w.subject);
        let now = (!again).then(|| w.now(&text)).flatten();
        now.map(|hint| all.push((w.subject.clone(), hint))).is_some()
    });
    all.extend(own);
    let first = all.first().cloned();
    if waiting.is_empty() {
        waiting.extend(first.clone().and_then(|(subject, hint)| Waiting::new(subject, hint, &text)));
    }
    if before + waiting.len() > 0 {
        rewrite_hint_state(&snap.sd, |state| {
            state.waiting.retain(|w| w.hint.0 != canon);
            let live = waiting.into_iter().filter(|w| !heard(&state.seen, &w.hint, &w.subject)).collect();
            state.wait(live);
            true
        });
    }
    if let Some((subject, hint)) = first {
        append_hint(&snap.sd, &snap.seat, &hint, &subject, sha256, text.lines().nth((hint.1 as usize).saturating_sub(1)));
    }
    all.into_iter().map(|(_, hint)| hint).collect()
}

/// The whole of `path` as text (bounded, no-follow; None on symlinks, binary and what is larger).
fn text_of(path: &Path) -> Option<String> {
    let (bytes, cut, _) = fleetd_infra::fs::read_no_follow_meta(path, CONTENT_HASH_MAX_BYTES, false).ok()?;
    (!cut).then(|| String::from_utf8(bytes).ok()).flatten()
}

/// 1-based line text of `path`, as [`text_of`] reads it.
pub(super) fn line_at(path: &Path, line_no: u64) -> Option<String> {
    let at = (line_no as usize).checked_sub(1)?;
    text_of(path)?.lines().nth(at).map(str::to_string)
}

/// `(file, kind, subject)` of a hint a session heard; its words count as a subject too.
pub(super) type Heard = (String, String, String);

#[derive(Default)]
pub(super) struct HintState {
    pub(super) seen: Vec<Heard>,
    pub(super) turn_pending: Vec<ActiveHint>,
    pub(super) waiting: Vec<Waiting>,
}

impl HintState {
    fn wait(&mut self, new: Vec<Waiting>) {
        self.waiting.extend(new);
        self.waiting.drain(..self.waiting.len().saturating_sub(HINTS_ACTIVE_CAP));
    }

    pub(super) fn prune_heard_waiting(&mut self) {
        self.waiting.retain(|w| !heard(&self.seen, &w.hint, &w.subject));
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ActiveHint {
    pub(super) file: String,
    pub(super) line: u64,
    pub(super) seat: String,
    #[serde(default)]
    pub(super) sha256: Option<String>,
    #[serde(default)]
    pub(super) line_text: Option<String>,
    #[serde(default, rename = "tool_use_id")]
    pub(super) delivered_tool_use_id: Option<String>,
}

pub(super) fn parse_hint_state(raw: &[u8]) -> HintState {
    let Ok(doc) = serde_json::from_slice::<Value>(raw) else { return HintState::default() };
    let arr = |k| doc.get(k).and_then(Value::as_array).into_iter().flatten();
    let seen = arr("seen").filter_map(|v| serde_json::from_value(v.clone()).ok()).collect();
    let turn_pending = arr("turn_pending").filter_map(|v| serde_json::from_value(v.clone()).ok()).collect();
    let waiting = arr("waiting").filter_map(|v| serde_json::from_value(v.clone()).ok()).collect();
    HintState { seen, turn_pending, waiting }
}

pub(super) fn serialize_hint_state(state: &HintState) -> Vec<u8> {
    let doc = serde_json::json!({"v": 1, "seen": state.seen, "turn_pending": state.turn_pending, "waiting": state.waiting});
    format!("{doc}\n").into_bytes()
}

pub(super) fn load_hint_state(sd: &Path) -> HintState {
    // fail-open-allow: no state yet, or an unread one, is a session that heard nothing
    fleetd_infra::fs::read_regular(&sd.join(HINTS_STATE)).map_or_else(|_| HintState::default(), |raw| parse_hint_state(&raw))
}

pub(super) fn rewrite_hint_state(sd: &Path, change: impl FnOnce(&mut HintState) -> bool) {
    let _ = std::fs::create_dir_all(sd);
    let lock = sd.join(HINTS_LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    let mut state = load_hint_state(sd);
    if change(&mut state) {
        let _ = atomic_write_no_sync(&sd.join(HINTS_STATE), &serialize_hint_state(&state), 0o600);
    }
}

pub(super) fn clear_turn_hints(sd: &Path) {
    let path = sd.join(HINTS_STATE);
    if std::fs::metadata(&path).is_err() {
        return;
    }
    rewrite_hint_state(sd, |state| {
        if state.turn_pending.is_empty() {
            return false;
        }
        state.turn_pending.clear();
        true
    });
}

pub(super) fn note_hint_changed(
    global_dir: &Path,
    sd: &Path,
    seat: &str,
    path: &str,
    mtime: SystemTime,
    len: u64,
    tool_use_id: Option<&str>,
) {
    if std::fs::metadata(sd.join(HINTS_STATE)).is_err() {
        return;
    }
    let mut bumped: Vec<String> = Vec::new();
    let mut current_sha: Option<Option<String>> = None;
    rewrite_hint_state(sd, |state| {
        if state.turn_pending.is_empty() {
            return false;
        }
        let before = state.turn_pending.len();
        state.turn_pending.retain(|entry| {
            if entry.file != path {
                return true;
            }
            if let (Some(deliv), Some(cur)) = (entry.delivered_tool_use_id.as_deref(), tool_use_id) {
                if deliv == cur {
                    return true;
                }
            }
            let sha = current_sha
                .get_or_insert_with(|| file_sha256_for_meta(Path::new(path), mtime, len))
                .as_deref();
            if let (Some(old), Some(cur)) = (entry.sha256.as_deref(), sha) {
                if old == cur {
                    return true;
                }
            }
            if let Some(ref old_line) = entry.line_text {
                if line_at(Path::new(path), entry.line).as_deref() == Some(old_line.as_str()) {
                    return true;
                }
            }
            bumped.push(if entry.seat.is_empty() { seat.to_string() } else { entry.seat.clone() });
            false
        });
        state.turn_pending.len() != before
    });
    for who in bumped {
        bump_seat(global_dir, &who, "hints_changed");
    }
}

pub(super) fn append_hint(sd: &Path, seat: &str, hint: &Hint, subject: &str, sha256: Option<&str>, line_text: Option<&str>) {
    let _ = std::fs::create_dir_all(sd);
    let path = sd.join(HINTS);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > FINDINGS_MAX {
            if let Ok(raw) = fleetd_infra::fs::read_regular(&path) {
                let keep_from = raw.len() / 2;
                let start = raw[keep_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| keep_from + i + 1)
                    .unwrap_or(raw.len());
                let _ = atomic_write_no_sync(&path, &raw[start..], 0o600);
                let _ = std::fs::remove_file(sd.join(HINTS_DELIVERED));
            }
        }
    }
    let at = now_epoch();
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let row = serde_json::json!({
        "id": id,
        "at": at,
        "file": hint.0,
        "line": hint.1,
        "kind": hint.2,
        "words": hint.3,
        "subject": subject,
        "seat": seat,
        "sha256": sha256,
        "line_text": line_text,
    });
    if let Some(mut f) = append_to(&path, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(format!("{row}\n").as_bytes());
    }
}

pub(super) fn checked_day_str(day: i64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

pub(super) fn parse_checked_day_name(name: &str) -> Option<i64> {
    let stem = name.strip_suffix(".jsonl")?;
    let (y, m, d) = fleetd_infra::time::parse_date(stem)?;
    Some(fleetd_infra::time::days_from_civil(y, m, d))
}

pub(super) fn prune_checked_dir(dir: &Path, today: i64, keep_days: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().ok().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(file_day) = entry.file_name().to_str().and_then(parse_checked_day_name) else {
            continue;
        };
        if today - file_day > keep_days {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(super) fn note_checked_cap_once(global_dir: &Path, day_str: &str, day_max_bytes: u64) {
    let state_dir = global_dir.join(".state");
    let marker = state_dir.join(CHECKED_LEDGER_CAPPED);
    if fleetd_infra::fs::read_regular(&marker)
        .ok()
        .is_some_and(|b| std::str::from_utf8(&b).ok().map(str::trim) == Some(day_str))
    {
        return;
    }
    let lock = state_dir.join(CHECKED_LEDGER_LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    if fleetd_infra::fs::read_regular(&marker)
        .ok()
        .is_some_and(|b| std::str::from_utf8(&b).ok().map(str::trim) == Some(day_str))
    {
        return;
    }
    let _ = atomic_write_no_sync(&marker, format!("{day_str}\n").as_bytes(), 0o644);
    rewrite_counters_dir(global_dir, |doc| {
        doc["checked_cap_day"] = Value::from(day_str);
    });
    crate::settle::saiddone::swallow(
        global_dir,
        "editcheck.checked_ledger",
        "day_cap",
        &format!("{CHECKED_LEDGER_DIR}/{day_str}.jsonl reached {day_max_bytes} B cap; stopped appending for today"),
    );
}

/// Whether the checker's output carries a `gap: <name>` line naming one of `gaps`.
pub(super) fn output_has_gap(text: &str, gaps: &BTreeSet<String>) -> bool {
    if gaps.is_empty() {
        return false;
    }
    text.lines().filter_map(|l| l.trim().strip_prefix("gap:")).any(|rest| {
        rest.split_whitespace()
            .next()
            .map(|w| w.trim_end_matches([';', ',']).to_ascii_lowercase())
            .is_some_and(|w| gaps.contains(&w))
    })
}

/// Why a run judged nothing, in the checker's own words: its `reason:` and `gap:` lines where it prints them, else
/// the first line that is no advisory hint, with the exit code; a run cut off by a signal or the clock says so.
pub(super) fn not_checked_reason(text: &str, code: Option<i32>) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let named: Vec<&str> = lines.clone().filter(|l| ["gap:", "reason:", "not checked:", "NOT JUDGED:"].iter().any(|p| l.starts_with(p))).collect();
    let said = if named.is_empty() {
        lines.find(|l| !l.contains(": hint: ")).unwrap_or("no output").to_string()
    } else {
        // The gap is the short name of the answer, so it leads and survives the cut.
        let (gap, rest): (Vec<&str>, Vec<&str>) = named.into_iter().partition(|l| l.starts_with("gap:"));
        [gap, rest].concat().join("; ")
    };
    let code = code.map_or_else(|| "killed".to_string(), |c| format!("exit {c}"));
    format!("{code}: {said}").chars().take(REASON_MAX).collect()
}

/// Append one checked-edit row to `.state/editcheck-checked/YYYY-MM-DD.jsonl` (append-only, no rewrites).
/// First write of a day prunes strictly `YYYY-MM-DD.jsonl` regular files older than 14 days in that folder;
/// reaching the 16 MiB per-day cap stops appending for today and records once.
pub(super) fn record_checked(
    snap: &Snap,
    path: &Path,
    sha256: Option<&str>,
    outcome: &str,
    hint_kind: Option<&str>,
    reason: Option<&str>,
) {
    record_checked_at(
        &snap.global_dir,
        &snap.seat,
        path,
        sha256,
        outcome,
        hint_kind.or(snap.suite_hinted.then_some("suite")),
        reason,
        Some((snap.known, snap.swept)),
        now_epoch().max(0.0) as u64,
        CHECKED_LEDGER_KEEP_DAYS,
        CHECKED_LEDGER_DAY_MAX_BYTES,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_checked_at(
    global_dir: &Path,
    seat: &str,
    path: &Path,
    sha256: Option<&str>,
    outcome: &str,
    hint_kind: Option<&str>,
    reason: Option<&str>,
    asked: Option<(f64, bool)>,
    now: u64,
    keep_days: i64,
    day_max_bytes: u64,
) {
    let state_dir = global_dir.join(".state");
    let dir = state_dir.join(CHECKED_LEDGER_DIR);
    let _ = std::fs::create_dir_all(&dir);
    let today = (now as i64).div_euclid(86_400);
    let day_str = checked_day_str(today);
    let ledger = dir.join(format!("{day_str}.jsonl"));
    if std::fs::symlink_metadata(&ledger).is_err() {
        let lock = state_dir.join(CHECKED_LEDGER_LOCK);
        if let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) {
            if std::fs::symlink_metadata(&ledger).is_err() {
                prune_checked_dir(&dir, today, keep_days);
                let _ = append_to(&ledger, &mut std::fs::OpenOptions::new());
            }
        }
    }
    let len = std::fs::symlink_metadata(&ledger).map(|m| m.len()).unwrap_or(0);
    if len >= day_max_bytes {
        note_checked_cap_once(global_dir, &day_str, day_max_bytes);
        return;
    }
    let mut row = serde_json::json!({
        "at": now,
        "seat": seat,
        "path": path.to_string_lossy(),
        "sha256": sha256,
        "outcome": outcome,
        "hint_kind": hint_kind,
        "reason": reason,
    });
    if let Some((known, swept)) = asked {
        row["known"] = Value::from(known.round() as u64);
        row["swept"] = Value::from(swept);
    }
    let line = format!("{row}\n");
    if len.saturating_add(line.len() as u64) > day_max_bytes {
        note_checked_cap_once(global_dir, &day_str, day_max_bytes);
        return;
    }
    if let Some(mut f) = append_to(&ledger, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

pub(super) fn append_findings(sd: &Path, findings: &[(String, u64, String)], edited: &Path, sha256: Option<&str>, command: &str, since: SystemTime) {
    if findings.is_empty() {
        return;
    }
    // A subagent's dir is made here: the parent's exists already (settlement writes its other files), so this is a
    // no-op on that path.
    let _ = std::fs::create_dir_all(sd);
    let path = sd.join(FINDINGS);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > FINDINGS_MAX {
            // Keep the tail half on a row boundary: deliveries are cursors, so dropped rows are simply gone.
            if let Ok(raw) = fleetd_infra::fs::read_regular(&path) {
                let keep_from = raw.len() / 2;
                let start = raw[keep_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| keep_from + i + 1)
                    .unwrap_or(raw.len());
                let _ = atomic_write_no_sync(&path, &raw[start..], 0o600);
                // The byte cursor no longer names a place in the rewritten file: drop it so the kept tail is
                // delivered once more rather than never.
                let _ = std::fs::remove_file(sd.join(DELIVERED));
            }
        }
    }
    let at = now_epoch();
    let since = since.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let edited_str = edited.to_string_lossy();
    let mut body = String::new();
    for (file, line, msg) in findings.iter().take(NOTE_MAX * 4) {
        let mut row = serde_json::json!({"id": id, "at": at, "since": since, "file": file, "line": line, "msg": msg});
        if let Some(hash) = sha256.filter(|h| !h.is_empty() && !edited_str.is_empty()) {
            row["edited"] = Value::from(edited_str.as_ref());
            row["sha256"] = Value::from(hash);
            // The checker that cached this text's verdict: a row delivery drops as stale forgets exactly it.
            row["command"] = Value::from(command);
        }
        body.push_str(&row.to_string());
        body.push('\n');
    }
    if let Some(mut f) = append_to(&path, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(body.as_bytes());
    }
    owe_parent(sd);
}

/// `.state/editcheck.json` per-seat counters under one lock: `ran` every execution, `reported` findings shown,
/// `unchecked` ran without a verdict (exit 2 "not checked", timeout, spawn failure), `skipped` the max_running
/// overflow — silent but counted, as the spec asks. `elsewhere`: a run that exited 101 with every error outside the
/// file it was asked about.
/// `hints_told` and `hints_changed`: advisory hints delivered and same-turn edits to the flagged place, kept apart from `reported`.
pub(super) fn bump(snap: &Snap, field: &str) {
    bump_seat(&snap.global_dir, &snap.seat, field);
}

pub(super) fn bump_seat(global_dir: &Path, seat: &str, field: &str) {
    rewrite_counters_dir(global_dir, |doc| {
        if !doc["seats"].is_object() {
            doc["seats"] = serde_json::json!({});
        }
        let Some(seats) = doc["seats"].as_object_mut() else { return };
        let row = seats.entry(seat.to_string()).or_insert_with(|| serde_json::json!({}));
        let n = row.get(field).and_then(Value::as_i64).unwrap_or(0) + 1;
        row[field] = Value::from(n);
    });
}

/// The most unsettled runs the record holds; [`BEAT_MIN_RUNS`] cannot ask for more.
pub(super) const UNSETTLED_CAP: usize = 200;

/// The estate's record of `edit_check.command` beside the counters, under `command`, read by the unified job beat (`timer:pass:edit-check`, `jobs-silent`): `unsettled`, one `{"at": time, "seat": seat}` per run since this seat last gave a verdict, `first`, what the first of them said, and `settled_at`, the time of that last verdict.
pub(super) fn note_check(snap: &Snap, settled: bool, said: impl FnOnce() -> String) {
    rewrite_counters(snap, |doc| {
        let now = now_epoch();
        if !doc.is_object() {
            *doc = serde_json::json!({"v": 1, "seats": {}});
        }
        if !doc["command"].is_object() {
            doc["command"] = serde_json::json!({});
        }
        let Some(row) = doc["command"].as_object_mut() else { return };
        if settled {
            // Clear this seat's blind runs and any legacy unattributed float timestamps (which belonged to no seat).
            let kept: Vec<Value> = row.get("unsettled").and_then(Value::as_array).map_or_else(Vec::new, |at| {
                at.iter().filter(|run| {
                    run.get("seat").and_then(Value::as_str).is_some_and(|s| s != snap.seat.as_str())
                }).cloned().collect()
            });
            row.insert("unsettled".to_string(), Value::from(kept));
            if let Some(firsts) = row.get_mut("first_by_seat").and_then(Value::as_object_mut) {
                firsts.remove(&snap.seat);
            }
            row.insert("settled_at".to_string(), Value::from(now));
            return;
        }
        let mut at = row.get("unsettled").and_then(Value::as_array).cloned().unwrap_or_default();
        let seat_has_run = at.iter().any(|run| run.get("seat").and_then(Value::as_str) == Some(snap.seat.as_str()));
        if !seat_has_run {
            let msg: String = said().chars().take(300).collect();
            if at.is_empty() {
                row.insert("first".to_string(), Value::from(msg.clone()));
            }
            let firsts = row.entry("first_by_seat").or_insert_with(|| serde_json::json!({}));
            if !firsts.is_object() {
                *firsts = serde_json::json!({});
            }
            if let Some(m) = firsts.as_object_mut() {
                m.insert(snap.seat.clone(), Value::from(msg));
            }
        }
        at.push(serde_json::json!({"at": now, "seat": snap.seat}));
        at.drain(..at.len().saturating_sub(UNSETTLED_CAP));
        row.insert("unsettled".to_string(), Value::from(at));
    });
}

pub(super) fn rewrite_counters(snap: &Snap, change: impl FnOnce(&mut Value)) {
    rewrite_counters_dir(&snap.global_dir, change);
}

pub const BEAT_JOB: &str = "timer:pass:edit-check";
/// Default rolling window over which an edit check must give a verdict per seat (1 h).
pub const BEAT_WINDOW_S: f64 = 3_600.0;
/// Unsettled runs for one seat inside [`BEAT_WINDOW_S`] before `timer:pass:edit-check` reads RED.
pub const BEAT_MIN_RUNS: usize = 20;
/// Re-evaluation cadence for the rolling window when no new editcheck writes arrive (5 min).
pub const BEAT_EVERY_S: u64 = 300;

pub fn case_window(counters: &Path, window_s: f64, min_runs: usize, now_s: f64) -> Result<fleetd_bones::clock::CaseWindow, String> {
    use std::io::ErrorKind;

    let bytes = match fleetd_infra::fs::read_regular(counters) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(fleetd_bones::clock::CaseWindow::default()),
        Err(e) => return Err(format!("not read: {}: {e}", counters.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("not read: {}: {e}", counters.display()))?;
    let mut seen = 0u64;
    let mut acted = 0u64;
    if let Some(seats) = doc.get("seats").and_then(Value::as_object) {
        for row in seats.values() {
            let ran = row.get("ran").and_then(Value::as_u64).unwrap_or(0);
            let unchecked = row.get("unchecked").and_then(Value::as_u64).unwrap_or(0);
            seen = seen.saturating_add(ran);
            acted = acted.saturating_add(ran.saturating_sub(unchecked));
        }
    }
    let row = &doc["command"];
    let last_act = row.get("settled_at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0).map(fleetd_infra::time::safe_system_time);
    let since = now_s - window_s;
    let hours = window_s / 3600.0;
    let runs: BTreeMap<&str, usize> = row["unsettled"].as_array().map_or_default(|at| {
        at.iter()
            .filter_map(|run| {
                let t = run.get("at").or(Some(run)).and_then(Value::as_f64)?;
                (t >= since).then(|| run["seat"].as_str().unwrap_or("unnamed seat"))
            })
            .fold(BTreeMap::new(), |mut by: BTreeMap<&str, usize>, seat| {
                *by.entry(seat).or_default() += 1;
                by
            })
    });
    let blind = runs.into_iter().max_by_key(|(_, n)| *n).filter(|(_, n)| *n >= min_runs);
    let detail = blind.map(|(seat, count)| {
        let first = row
            .get("first_by_seat")
            .and_then(|m| m.get(seat))
            .and_then(Value::as_str)
            .or_else(|| row.get("first").and_then(Value::as_str))
            .unwrap_or("not recorded");
        format!("edit-check edit_check.command is blind: {count} runs in {hours} h for {seat} and none gave a verdict. First: {first}")
    });
    let unacted = blind.map_or(0, |(_, count)| count as u64);
    Ok(fleetd_bones::clock::CaseWindow {
        seen: seen.max(unacted),
        acted,
        unacted,
        last_act,
        detail,
    })
}

/// Resident beat pass for [`BEAT_JOB`], reporting `.state/editcheck.json` into `Ctx::cases_window`.
pub struct BeatPass {
    counters: PathBuf,
    window_s: f64,
    min_runs: usize,
    every: Duration,
    last_sig: Option<(u64, u64, u64)>,
}

impl BeatPass {
    pub fn new(global: &Path) -> Self {
        Self {
            counters: global.join(".state").join(COUNTERS),
            window_s: BEAT_WINDOW_S,
            min_runs: BEAT_MIN_RUNS,
            every: Duration::from_secs(BEAT_EVERY_S),
            last_sig: None,
        }
    }

    pub fn with_window(mut self, window_s: f64, min_runs: usize) -> Self {
        self.window_s = window_s.max(1.0);
        self.min_runs = min_runs.max(1);
        self
    }
}

impl fleetd_bones::clock::Body for BeatPass {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        ctx.wake_in(self.every);
        let now_s = ctx
            .now
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        match case_window(&self.counters, self.window_s, self.min_runs, now_s) {
            Ok(w) => {
                let sig = (w.seen, w.acted, w.unacted);
                let changed = self.last_sig.replace(sig).is_some_and(|prev| prev != sig);
                ctx.cases_window(w);
                if changed {
                    fleetd_bones::clock::Outcome::Changed
                } else {
                    fleetd_bones::clock::Outcome::Unchanged
                }
            }
            Err(why) => fleetd_bones::clock::Outcome::Failed(why),
        }
    }
}

/// Mount [`BEAT_JOB`] on the bones clock watching `<global>/.state/editcheck.json`.
pub fn mount_beat(bones: &fleetd_bones::Bones, global: &Path) -> Result<(), String> {
    bones.mount(
        BEAT_JOB,
        fleetd_bones::clock::Mount {
            inputs: vec![fleetd_bones::clock::Input::File(global.join(".state").join(COUNTERS))],
            due_in: Some(Duration::from_secs(BEAT_EVERY_S)),
            at_start: true,
            doc: "watches .state/editcheck.json for per-seat unsettled edit_check.command runs".into(),
            body: Box::new(BeatPass::new(global).with_window(BEAT_WINDOW_S, BEAT_MIN_RUNS)),
        },
    )
}

pub(super) fn rewrite_counters_dir(global_dir: &Path, change: impl FnOnce(&mut Value)) {
    let dir = global_dir.join(".state");
    let _ = std::fs::create_dir_all(&dir);
    let lock = dir.join(LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    let path = dir.join(COUNTERS);
    let mut doc: Value = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({"v": 1, "seats": {}}));
    change(&mut doc);
    let _ = atomic_write_no_sync(&path, format!("{doc}\n").as_bytes(), 0o644);
}

