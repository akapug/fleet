use super::*;
use std::collections::HashSet;

/// The file the call this answer stands before is about to edit: an edit tool's PreToolUse, no other event.
pub(super) fn about_to_edit(payload: &Map<String, Value>) -> Option<PathBuf> {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    if text("hook_event_name") != "PreToolUse" || !crate::hosted::EDIT_TOOLS.contains(&text("tool_name")) {
        return None;
    }
    Some(Path::new(text("cwd")).join(edited_path(payload)?))
}

/// The soonest context answer after findings landed carries them as ONE note and stages `editcheck_spend`, whose
/// sink advances the session's delivered cursor past exactly what was shown — findings appended mid-answer are
/// never eaten undelivered. Advisory hints ride separately under their own headline ("one thing to look at"),
/// capped at one per delivery and suppressed whenever the same file has real errors in this delivery.
pub fn deliver(global_dir: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    // Only the owner of the findings hears them: the parent's own answer reads the parent's dir, a subagent's
    // answer (same session_id, its agent_id) reads that agent's dir. A helper that ended has no answer to come, so
    // its parent's reads the rows it never heard; one sent on hears its own again.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let key = owner_key(sid, agent);
    let sd = session_dir(global_dir, &key);
    if payload.get("hook_event_name").and_then(Value::as_str) == Some("UserPromptSubmit") {
        clear_turn_hints(&sd);
    }
    if !agent.is_empty() && sd.join(ENDED_MARK).exists() {
        owe_helper(&session_dir(global_dir, sid), agent, |_| {
            let _ = std::fs::remove_file(sd.join(ENDED_MARK));
            false
        });
    }
    let (editing, mut room) = (about_to_edit(payload), NOTE_MAX);
    let mut error_files = deliver_findings(&sd, &key, None, editing.as_deref(), &mut room, notes, after);
    if agent.is_empty() {
        for (helper, at) in owed_helpers(&sd) {
            if room == 0 {
                break;
            }
            let (key, staged) = (owner_key(sid, &helper), after.len());
            let own = session_dir(global_dir, &key);
            if at.as_f64().is_none_or(|at| now_epoch() - at >= OWED_S) {
                owe_helper(&sd, &helper, |_| false);
                continue;
            }
            error_files.extend(deliver_findings(&own, &key, Some(&helper), editing.as_deref(), &mut room, notes, after));
            if after.len() == staged {
                owe_helper(&sd, &helper, |listed| listed && untold_rows(&own));
            }
        }
    }
    deliver_hints(&sd, &key, payload.get("tool_use_id").and_then(Value::as_str), &error_files, notes, after);
}

/// The parent session dir and helper id recorded when this helper ended, if it is still marked ended on disk.
fn ended_mark(sd: &Path) -> Option<(PathBuf, String)> {
    let raw = fleetd_infra::fs::read_regular(&sd.join(ENDED_MARK)).ok()?;
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    let parent = doc.get("parent").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let helper = doc.get("helper").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    Some((PathBuf::from(parent), helper.to_string()))
}

/// Rows just landed in `sd`: a helper that ended cannot hear them, so its parent is to.
pub(super) fn owe_parent(sd: &Path) {
    let Some((parent, helper)) = ended_mark(sd) else { return };
    owe_helper(&parent, &helper, |_| sd.join(ENDED_MARK).exists() && untold_rows(sd));
}

/// The ended helpers whose untold rows this parent is to hear, and since when. No file, the usual case, is none.
fn owed_helpers(parent: &Path) -> Map<String, Value> {
    fleetd_infra::fs::read_regular(&parent.join(OWED_HELPERS)).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

/// Put `helper` on its parent's list while `owed` says so, else take it off. One hand at a time, and `owed` is asked
/// under it: a row that lands while the list is told is never left off.
fn owe_helper(parent: &Path, helper: &str, owed: impl FnOnce(bool) -> bool) {
    static LIST: Mutex<()> = Mutex::new(());
    let _one = LIST.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = owed_helpers(parent);
    let listed = list.contains_key(helper);
    if owed(listed) == listed {
        return;
    }
    if listed {
        list.remove(helper);
    } else {
        list.insert(helper.to_string(), Value::from(now_epoch()));
    }
    let path = parent.join(OWED_HELPERS);
    if list.is_empty() {
        let _ = std::fs::remove_file(path);
    } else {
        let _ = atomic_write_no_sync(&path, Value::Object(list).to_string().as_bytes(), 0o600);
    }
}

/// The offset a delivered-cursor file holds; 0 where there is none.
fn cursor(path: &Path) -> u64 {
    fleetd_infra::fs::read_regular(path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn untold_rows(sd: &Path) -> bool {
    std::fs::metadata(sd.join(FINDINGS))
        .is_ok_and(|meta| meta.len() <= FINDINGS_MAX * 4 && meta.len() > cursor(&sd.join(DELIVERED)))
}

/// One row to be told.
struct Found {
    checkout: Option<PathBuf>,
    file: String,
    line: u64,
    msg: String,
    row: Value,
    after_since: Option<PathBuf>,
}

/// The file a finding's line stands in: the checker names it absolutely (maybe under the checkout of the node that
/// compiled it) or relative to some folder from the edited file up to its checkout.
pub(super) fn named_file(file: &str, edited: &Path) -> Option<PathBuf> {
    let file = Path::new(file);
    if file.is_absolute() && file.is_file() {
        return Some(file.to_path_buf());
    }
    let mut parts = file.components();
    if file.is_absolute() {
        parts.next();
    }
    loop {
        let rest = parts.as_path();
        if rest.as_os_str().is_empty() {
            return None;
        }
        let found = edited.ancestors().skip(1).take(CHECKOUT_MAX_DEPTH).map(|dir| dir.join(rest)).find(|p| p.is_file());
        if found.is_some() || file.is_relative() {
            return found;
        }
        parts.next();
    }
}

const OLD_WORDS: &str = "stood before your edit";

/// How many files one delivery asks git about; past it problems are told as found, as today.
const HEAD_ASK_MAX: usize = 8;

/// A file's old faults in one delivery: how many, the first line, and the rows to hold if untold.
struct OldFault {
    file: String,
    first: u64,
    count: usize,
    rows: Vec<Value>,
}

/// The new-side lines a `git diff -U0` touches, and the first of them.
struct HeadLines {
    changed: BTreeSet<u64>,
    first: u64,
}

fn mark_once(once: &mut Map<String, Value>, file: &str, msg: &str) {
    let list = once.entry(file.to_string()).or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = match list.take() {
            Value::Null => Value::Array(Vec::new()),
            held => Value::Array(vec![held]),
        };
    }
    if let Some(list) = list.as_array_mut() {
        if !list.iter().any(|m| m.as_str() == Some(msg)) {
            list.push(Value::from(msg));
        }
    }
}

/// The bound and cap on one git ask about a file's HEAD state.
const HEAD_ASK_BOUND: Duration = Duration::from_secs(2);
const HEAD_ASK_CAP: usize = 1 << 20;

/// One git question about `file`, bounded and locked-down like the sweep's own asks; None on any
/// failure — no worktree above it, a refusal, no answer inside the cap — and the caller tells as found.
fn git_asked(dir: &Path, args: &[&str]) -> Option<String> {
    crate::facts::git::run_git_quiet_ok(dir, args, HEAD_ASK_BOUND, HEAD_ASK_CAP)
}

/// The new-side line numbers `file`'s uncommitted diff against HEAD touches, and its first changed
/// line; None when the file is not in HEAD (new in the lane: every problem is the edit's own) or git
/// cannot say. Asked once per file per delivery through `cache`.
fn head_changes<'a>(file: &Path, cache: &'a mut HashMap<PathBuf, Option<HeadLines>>) -> Option<&'a HeadLines> {
    // A file the cache has already answered stays answered even past the cap: the cap bounds what
    // is asked, never what was answered.
    if cache.contains_key(file) {
        // The get borrows `cache` only inside this block; the borrow ends with the return value.
        return cache.get(file)?.as_ref();
    }
    if cache.len() >= HEAD_ASK_MAX {
        return None;
    }
    cache
        .entry(file.to_path_buf())
        .or_insert_with(|| {
            let dir = file.parent()?;
            let name = file.file_name()?.to_string_lossy().into_owned();
            let in_head = git_asked(dir, &["ls-tree", "HEAD", "--", name.as_str()]).is_some_and(|out| !out.trim().is_empty());
            if !in_head {
                return None;
            }
            let diff = git_asked(dir, &["diff", "-U0", "HEAD", "--", name.as_str()])?;
            Some(parse_u0(&diff))
        })
        .as_ref()
}

/// The `+start,count` hunks of a `git diff -U0`: every new-side line a hunk covers changed.
fn parse_u0(diff: &str) -> HeadLines {
    let mut changed = BTreeSet::new();
    for line in diff.lines() {
        let Some(hunk) = line.strip_prefix("@@ -") else { continue };
        let Some((_, plus)) = hunk.split_once(" +") else { continue };
        let spec = plus.split(" @@").next().unwrap_or(plus);
        let mut it = spec.split(',');
        let (Ok(start), count) = (
            it.next().unwrap_or("").trim().parse::<u64>(),
            it.next().and_then(|c| c.trim().parse::<u64>().ok()).unwrap_or(1),
        ) else {
            continue;
        };
        if start == 0 {
            if count == 0 {
                changed.insert(1); // a deletion at the top shifts every line under it
            }
            continue;
        }
        if count == 0 {
            // A deletion covers no new-side line, but the break it makes reads at the lines around
            // the gap: mark both, so nothing there is called untouched.
            changed.insert(start);
            changed.insert(start.saturating_add(1));
        } else {
            changed.extend(start..start.saturating_add(count));
        }
    }
    let first = changed.iter().next().copied().unwrap_or(u64::MAX);
    HeadLines { changed, first }
}

/// Whether `msg` is a line-local style fault that may be called old: shellcheck's SC code — it
/// survives the checker's finding JSON for shell warnings and a compiler's `[SCnnnn]` — or a parse
/// error, old only before the changed place. A type error on an unchanged line can be the edit's
/// own — a renamed function, a missing import — and is never old.
fn style_fault(msg: &str, line: u64, first_changed: u64) -> bool {
    has_sc_code(msg) || (is_parse_fault(msg) && line < first_changed)
}

/// `SC` and four digits, bounded so `XSC1073`, `SC10730` and a word holding the letters are not codes.
fn has_sc_code(msg: &str) -> bool {
    let b = msg.as_bytes();
    (0..b.len().saturating_sub(5)).any(|i| {
        b[i] == b'S'
            && b[i + 1] == b'C'
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
            && b[i + 2..i + 6].iter().all(u8::is_ascii_digit)
            && (i + 6 == b.len() || !b[i + 6].is_ascii_alphanumeric())
    })
}

enum Stood {
    /// Not old: told as this edit's problem, as today.
    No,
    /// Old, told once per file after the real findings, as today.
    Old,
    /// Old of a file the lane did not change: told nowhere, spent.
    Silent,
}

/// Whether this finding stood before the edit: a style fault on a line the file's uncommitted diff against HEAD did not touch, in a file HEAD holds, that an earlier answer already carried — a check of the standing content reported the same file, line and words.
fn stood_before(
    f: &Found,
    editing: Option<&Path>,
    seen: &HashSet<(String, u64, String)>,
    cache: &mut HashMap<PathBuf, Option<HeadLines>>,
) -> Stood {
    if !(has_sc_code(&f.msg) || is_parse_fault(&f.msg)) {
        return Stood::No;
    }
    let anchor = f
        .row
        .get("edited")
        .and_then(Value::as_str)
        .map(Path::new)
        .or(editing)
        .unwrap_or_else(|| Path::new(f.file.as_str()));
    let Some(named) = named_file(&f.file, anchor) else { return Stood::No };
    if has_sc_code(&f.msg) && head_changes(&named, cache).is_some_and(|head| head.changed.is_empty() && same_as_main(&named)) {
        return Stood::Silent;
    }
    if !seen.contains(&(f.file.clone(), f.line, f.msg.clone())) {
        return Stood::No;
    }
    let Some(head) = head_changes(&named, cache) else { return Stood::No };
    if !head.changed.contains(&f.line) && style_fault(&f.msg, f.line, head.first) {
        Stood::Old
    } else {
        Stood::No
    }
}

fn same_as_main(file: &Path) -> bool {
    let Some(dir) = file.parent() else { return false };
    let Some(name) = file.file_name().map(|n| n.to_string_lossy().into_owned()) else { return false };
    for reference in ["origin/main", "origin/HEAD"] {
        let Some(out) = git_asked(dir, &["merge-base", "HEAD", reference]) else { continue };
        let base = out.trim();
        if base.is_empty() {
            continue;
        }
        return git_asked(dir, &["diff", "-U0", base, "--", name.as_str()]).is_some_and(|diff| diff.trim().is_empty());
    }
    false
}

/// The parse-error half of [`style_fault`], split out so [`stood_before`] can skip the git ask for
/// messages that are no style fault at all.
fn is_parse_fault(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    ["syntax", "parse error", "unexpected token", "unexpected end of file", "unclosed delimiter", "unterminated"]
        .iter()
        .any(|word| low.contains(word))
}

pub(super) fn forget_dropped(sd: &Path, row: &Value, edited: &str, named: &Path, named_mtime: SystemTime, after: &mut Vec<ValidatedEffect>) {
    let (Some(command), Some(sha256)) = (
        row.get("command").and_then(Value::as_str).filter(|s| !s.is_empty()),
        row.get("sha256").and_then(Value::as_str).filter(|s| !s.is_empty()),
    ) else {
        return;
    };
    let mark = (sd.to_path_buf(), PathBuf::from(edited), sha256.to_string(), named.to_path_buf(), named_mtime);
    {
        let mut forgot = FORGOT.lock().unwrap_or_else(|e| e.into_inner());
        if forgot.iter().any(|m| *m == mark) {
            return;
        }
        if forgot.len() >= EDITS_CAP {
            forgot.pop_front();
        }
        forgot.push_back(mark);
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_forget",
        "args": {"command": command, "path": edited, "sha256": sha256},
    })) {
        after.push(effect);
    }
}

/// The words of the checks' test-size finding (checks/testsizegrowth.go).
const GROWTH: &str = "more than a change may add";

/// The words of the checks' danger-test finding (checks/dangertests.go): a test whose `danger:` line named what is
/// lost without it is gone from the tree. Like GROWTH it is a state of the tree, not an event: the checker says it
/// after every edit for as long as the test stays gone, and a state heard once is heard once.
const DANGER_GONE: &str = "guards a named danger and is gone";

/// Whether `file`'s once-told entry already holds `msg`.
fn once_heard(once: &Map<String, Value>, file: &str, msg: &str) -> bool {
    match once.get(file) {
        Some(Value::Array(list)) => list.iter().any(|m| m.as_str() == Some(msg)),
        Some(other) => other.as_str() == Some(msg),
        None => false,
    }
}

/// The rows of `sd` nobody has heard, each once, in at most `room` lines of a note; `helper` is the ended helper they were for, whose files of many rows get one line each.
pub(super) fn deliver_findings(
    sd: &Path,
    key: &str,
    helper: Option<&str>,
    editing: Option<&Path>,
    room: &mut usize,
    notes: &mut Vec<String>,
    after: &mut Vec<ValidatedEffect>,
) -> BTreeSet<String> {
    let mut held = Vec::new();
    let mut error_files = BTreeSet::new();
    let path = sd.join(FINDINGS);
    let Ok(meta) = std::fs::metadata(&path) else { return error_files };
    if meta.len() > FINDINGS_MAX * 4 {
        return error_files;
    }
    let delivered = cursor(&sd.join(DELIVERED)) as usize;
    if meta.len() <= delivered as u64 {
        return error_files;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return error_files };
    if raw.len() <= delivered {
        return error_files;
    }
    let fresh = &raw[delivered..];
    // Deliver whole rows only: a row still being appended waits for the next answer.
    let end = fresh.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    if end == 0 {
        return error_files;
    }
    let mut found: Vec<Found> = Vec::new();
    let mut said = BTreeSet::new();
    let mut held_files = BTreeSet::new();
    let mut seen: HashSet<(String, u64, String)> = HashSet::new();
    for line in String::from_utf8_lossy(&raw[..delivered]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let (Some(file), Some(line_no), Some(msg)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("msg").and_then(Value::as_str),
        ) {
            seen.insert((file.to_string(), line_no, msg.to_string()));
        }
    }
    let once_path = sd.join("once_told.json");
    // fail-open-allow: marks that do not read cost one more telling of the note, never a finding.
    let mut once: Map<String, Value> = std::fs::read(&once_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut current_shas: HashMap<String, Option<String>> = HashMap::new();
    for line in String::from_utf8_lossy(&fresh[..end]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(file), Some(line_no), Some(msg)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("msg").and_then(Value::as_str),
        ) else {
            continue;
        };
        if let Some(editing) = editing {
            let edited = Path::new(v.get("edited").and_then(Value::as_str).unwrap_or(file));
            if edited == editing || named_file(file, edited).is_some_and(|named| named == editing) {
                error_files.insert(file.to_string()); // and no hint of this file goes out beside the edit either
                held_files.insert(file.to_string());
                held.push(v.clone());
                continue;
            }
        }
        if let Some(want_sha) = v.get("sha256").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let target = v
                .get("edited")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| Path::new(file).is_absolute().then_some(file));
            if let Some(edited) = target {
                let cur = current_shas
                    .entry(edited.to_string())
                    .or_insert_with(|| file_sha256(Path::new(edited)));
                if cur.as_deref() != Some(want_sha) {
                    continue;
                }
            }
        }
        // The file the line stands in may be another than the edited one: changed since the run began, the line is old.
        let edited = v.get("edited").and_then(Value::as_str).unwrap_or(file);
        if let Some(since) = v.get("since").and_then(Value::as_f64) {
            // (The edited file itself is judged by its bytes above: reverted to them, its verdict stands again.)
            let named = named_file(file, Path::new(edited))
                .filter(|named| named != Path::new(edited))
                .and_then(|named| {
                    std::fs::metadata(&named)
                        .and_then(|m| m.modified())
                        .ok()
                        .map(|mtime| (named, mtime))
                });
            if let Some((named_path, named_mtime)) = named.filter(|(_, mtime)| {
                mtime.duration_since(SystemTime::UNIX_EPOCH).is_ok_and(|m| m.as_secs_f64() > since)
            }) {
                forget_dropped(sd, &v, edited, &named_path, named_mtime, after);
                continue;
            }
        }
        if (msg.contains(GROWTH) || msg.contains(DANGER_GONE)) && once_heard(&once, file, msg) {
            continue;
        }
        error_files.insert(file.to_string());
        // One file stands in several checkouts of a repository, and a sweep speaks of one the agent has left: a true error
        // there read as a false one here. A whole path says it already.
        let checkout = (!Path::new(file).is_absolute())
            .then(|| Path::new(edited).ancestors().skip(1).find(|dir| dir.join(".git").exists()).map(Path::to_path_buf))
            .flatten();
        let after_since = v
            .get("since")
            .and_then(Value::as_f64)
            .and_then(|since| checkout.as_deref().and_then(|root| edited_after_since(sd, since, root, Path::new(edited))));
        if said.insert((checkout.clone(), file.to_string(), line_no, msg.to_string())) {
            found.push(Found { checkout, file: file.to_string(), line: line_no, msg: msg.to_string(), row: v, after_since });
        }
    }
    if helper.is_some() {
        found.sort_by(|a, b| (&a.checkout, &a.file).cmp(&(&b.checkout, &b.file)));
    }
    let mut old: BTreeMap<String, OldFault> = BTreeMap::new();
    let mut real: Vec<Found> = Vec::with_capacity(found.len());
    let mut silent_files: BTreeSet<String> = BTreeSet::new();
    let mut head_cache: HashMap<PathBuf, Option<HeadLines>> = HashMap::new();
    for f in found {
        match stood_before(&f, editing, &seen, &mut head_cache) {
            Stood::Silent => {
                silent_files.insert(f.file.clone());
            }
            Stood::Old => {
                let g = old.entry(f.file.clone()).or_insert_with(|| OldFault {
                    file: f.file.clone(),
                    first: u64::MAX,
                    count: 0,
                    rows: Vec::new(),
                });
                g.count += 1;
                g.first = g.first.min(f.line);
                g.rows.push(f.row);
            }
            Stood::No => real.push(f),
        }
    }
    let found = real;
    // A file whose problems all stood before the edit has no error of this edit: its hints may go out —
    // unless a row of it is held for the file being edited, whose error is still owed.
    let real_files: BTreeSet<&str> = found.iter().map(|f| f.file.as_str()).collect();
    let old_files: BTreeSet<&str> = old.keys().map(String::as_str).collect();
    error_files.retain(|ef| real_files.contains(ef.as_str()) || !(old_files.contains(ef.as_str()) || silent_files.contains(ef.as_str())) || held_files.contains(ef));
    let lines: Vec<&[Found]> = found
        .chunk_by(|a, b| (&a.checkout, &a.file) == (&b.checkout, &b.file))
        .flat_map(|rows| rows.chunks(if helper.is_some() && rows.len() > HELPER_FILE_ROWS { rows.len() } else { 1 }))
        .collect();
    let (told, waiting) = lines.split_at(lines.len().min(*room));
    *room -= told.len();
    // Old faults get what the findings leave, one line per file after them; one already told for the
    // file this session is spent silently, and one the note has no room for waits like a finding.
    let mut old_told: Vec<&OldFault> = Vec::new();
    let mut old_waiting: Vec<&OldFault> = Vec::new();
    for g in old.values() {
        if once_heard(&once, &g.file, OLD_WORDS) {
            continue;
        }
        if *room == 0 {
            old_waiting.push(g);
            continue;
        }
        *room -= 1;
        old_told.push(g);
    }
    let left: usize = waiting.iter().map(|rows| rows.len()).sum::<usize>() + old_waiting.iter().map(|g| g.count).sum::<usize>();
    if !told.is_empty() || !old_told.is_empty() {
        let whose = helper.map(|id| format!(" from a helper that ended ({id})")).unwrap_or_default();
        let mut note = format!("[fleet edit-check] automatic check found {} problem(s){whose}:", told.iter().map(|rows| rows.len()).sum::<usize>());
        let mut said: Option<&Path> = None;
        let mut clause_file: Option<&Path> = None;
        for rows in told {
            // Of many, an error before what else a check says.
            let first = rows.iter().find(|r| r.msg.starts_with("error")).unwrap_or(&rows[0]);
            if let Some(checkout) = first.checkout.as_deref().filter(|here| said != Some(*here)) {
                // Emit the clause for the previous checkout before starting this one.
                if let Some(cf) = clause_file {
                    note.push_str(&format!(
                        "\n(checked before your last edit of {}; the check of that edit follows)",
                        cf.display()
                    ));
                }
                note.push_str(&format!("\nin {}:", checkout.display()));
                said = Some(checkout);
                clause_file = None;
            }
            note.push_str(&format!("\n{}:{}: {}", first.file, first.line, first.msg));
            if rows.len() > 1 {
                note.push_str(&format!(" (and {} more in this file)", rows.len() - 1));
            }
            // Record the first after-since file seen for this checkout (at most two files named).
            if clause_file.is_none() {
                if let Some(ref af) = first.after_since {
                    clause_file = Some(af.as_path());
                }
            }
        }
        // Emit the clause for the last checkout.
        if let Some(cf) = clause_file {
            note.push_str(&format!(
                "\n(checked before your last edit of {}; the check of that edit follows)",
                cf.display()
            ));
        }
        for g in &old_told {
            note.push_str(&format!("\n{}: {OLD_WORDS}: {}, first at {}", g.file, g.count, g.first));
        }
        if left > 0 {
            note.push_str(&format!("\n… and {left} more with the next answer"));
        }
        notes.push(note);
        let states: Vec<_> = told
            .iter()
            .flat_map(|rows| rows.iter())
            .filter(|r| r.msg.contains(GROWTH) || r.msg.contains(DANGER_GONE))
            .collect();
        for r in &states {
            mark_once(&mut once, &r.file, &r.msg);
        }
        for g in &old_told {
            mark_once(&mut once, &g.file, OLD_WORDS);
        }
        if !states.is_empty() || !old_told.is_empty() {
            let _ = atomic_write_no_sync(&once_path, Value::Object(once).to_string().as_bytes(), 0o600);
        }
    }
    held.extend(waiting.iter().flat_map(|rows| rows.iter()).map(|found| found.row.clone()));
    held.extend(old_waiting.iter().flat_map(|g| g.rows.iter()).cloned());
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_spend",
        "args": {"session": key, "offset": format!("{delivered}..{}", delivered + end), "held": held},
    })) {
        after.push(effect);
    }
    error_files
}

pub(super) fn deliver_hints(
    sd: &Path,
    key: &str,
    tool_use_id: Option<&str>,
    error_files: &BTreeSet<String>,
    notes: &mut Vec<String>,
    after: &mut Vec<ValidatedEffect>,
) {
    let path = sd.join(HINTS);
    let Ok(meta) = std::fs::metadata(&path) else { return };
    if meta.len() > FINDINGS_MAX * 4 {
        return;
    }
    let delivered = cursor(&sd.join(HINTS_DELIVERED)) as usize;
    if meta.len() <= delivered as u64 {
        return;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    if raw.len() <= delivered {
        return;
    }
    let fresh = &raw[delivered..];
    let end = fresh.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    if end == 0 {
        return;
    }
    let seen = load_hint_state(sd).seen;
    let mut chosen: Option<Value> = None;
    for line in String::from_utf8_lossy(&fresh[..end]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(file), Some(line_no), Some(kind), Some(words)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("kind").and_then(Value::as_str),
            v.get("words").and_then(Value::as_str),
        ) else {
            continue;
        };
        if error_files.iter().any(|ef| ef == file || names_file(ef, Path::new(file), Path::new("/"))) {
            // It is among the waiting: the clean run that ends the error tells it again.
            continue;
        }
        let subject = v.get("subject").and_then(Value::as_str).unwrap_or(words);
        if heard(&seen, &(file.to_string(), line_no, kind.to_string(), words.to_string()), subject) {
            continue;
        }
        notes.push(format!("[fleet edit-check] one thing to look at:\n{file}:{line_no}: hint: {kind}: {words}"));
        chosen = Some(serde_json::json!({
            "file": file,
            "line": line_no,
            "kind": kind,
            "words": words,
            "subject": subject,
            "seat": v.get("seat").and_then(Value::as_str).unwrap_or(""),
            "sha256": v.get("sha256").cloned().unwrap_or(Value::Null),
            "line_text": v.get("line_text").cloned().unwrap_or(Value::Null),
            "tool_use_id": tool_use_id,
        }));
        break;
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_hint_spend",
        "args": {
            "session": key,
            "offset": (delivered + end).to_string(),
            "told": chosen.unwrap_or(Value::Null),
        },
    })) {
        after.push(effect);
    }
}

/// The hint spend sink: advances the delivered cursor, records what the hint is about and its words as heard, with its
/// same-turn active state, and bumps per-seat `hints_told` when a hint was delivered.
pub fn spend_hint(global_dir: &Path, session: &str, offset: &str, told: &Value) {
    if session.is_empty() {
        return;
    }
    let Ok(new) = offset.trim().parse::<u64>() else { return };
    let sd = session_dir(global_dir, session);
    let path = sd.join(HINTS_DELIVERED);
    if new > cursor(&path) {
        let _ = atomic_write_no_sync(&path, format!("{new}\n").as_bytes(), 0o600);
    }
    let Some(obj) = told.as_object() else { return };
    let (Some(file), Some(line_no), Some(kind), Some(words)) = (
        obj.get("file").and_then(Value::as_str),
        obj.get("line").and_then(Value::as_u64),
        obj.get("kind").and_then(Value::as_str),
        obj.get("words").and_then(Value::as_str),
    ) else {
        return;
    };
    let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("");
    let subject = obj.get("subject").and_then(Value::as_str).unwrap_or(words);
    let hint: Hint = (file.to_string(), line_no, kind.to_string(), words.to_string());
    let mut newly_recorded = false;
    rewrite_hint_state(&sd, |state| {
        if heard(&state.seen, &hint, subject) {
            return false;
        }
        state.seen.push((file.to_string(), kind.to_string(), subject.to_string()));
        if subject != words {
            state.seen.push((file.to_string(), kind.to_string(), words.to_string()));
        }
        if state.seen.len() > HINTS_SEEN_CAP {
            let extra = state.seen.len() - HINTS_SEEN_CAP;
            state.seen.drain(..extra);
        }
        state.prune_heard_waiting();
        state.turn_pending.push(ActiveHint {
            file: file.to_string(),
            line: line_no,
            seat: seat.to_string(),
            sha256: obj.get("sha256").and_then(Value::as_str).map(str::to_string),
            line_text: obj.get("line_text").and_then(Value::as_str).map(str::to_string),
            delivered_tool_use_id: obj.get("tool_use_id").and_then(Value::as_str).map(str::to_string),
        });
        if state.turn_pending.len() > HINTS_ACTIVE_CAP {
            let extra = state.turn_pending.len() - HINTS_ACTIVE_CAP;
            state.turn_pending.drain(..extra);
        }
        newly_recorded = true;
        true
    });
    if newly_recorded && !seat.is_empty() {
        bump_seat(global_dir, seat, "hints_told");
    }
}

/// Parse a spend offset: `"from..new"` carries the starting cursor this delivery read from so staggered
/// parallel spends do not duplicate `held` rows; plain `"new"` remains accepted for backward compatibility.
fn parse_spend_offset(offset: &str) -> Option<(Option<u64>, u64)> {
    let trimmed = offset.trim();
    if let Some((from, new)) = trimmed.split_once("..") {
        Some((Some(from.parse::<u64>().ok()?), new.parse::<u64>().ok()?))
    } else {
        Some((None, trimmed.parse::<u64>().ok()?))
    }
}

/// The spend sink's write: serialized under `SPEND`, the delivered cursor moves to `offset` (never backwards — an
/// older spend landing after a newer one cannot un-deliver findings). The `held` rows are appended again first, and
/// only when the cursor still stands where this delivery read from; if appending `held` fails, the cursor stays
/// untouched so no held row is lost.
pub fn spend(global_dir: &Path, session: &str, offset: &str, held: &Value) {
    if session.is_empty() {
        return;
    }
    let Some((from, new)) = parse_spend_offset(offset) else { return };
    static SPEND: Mutex<()> = Mutex::new(());
    let _one = SPEND.lock().unwrap_or_else(|e| e.into_inner());
    let sd = session_dir(global_dir, session);
    let path = sd.join(DELIVERED);
    let cur = cursor(&path);
    if new <= cur || from.is_some_and(|f| cur < f) {
        return;
    }
    let rows: String = held.as_array().into_iter().flatten().map(|row| format!("{row}\n")).collect();
    if !rows.is_empty() {
        if from.is_some_and(|f| cur != f) {
            return;
        }
        let Some(mut f) = append_to(&sd.join(FINDINGS), &mut std::fs::OpenOptions::new()) else {
            return;
        };
        use std::io::Write;
        if f.write_all(rows.as_bytes()).is_err() {
            return;
        }
    }
    let _ = atomic_write_no_sync(&path, format!("{new}\n").as_bytes(), 0o600);
    if let Some((sid, helper)) = session.split_once("/agents/") {
        owe_helper(&session_dir(global_dir, sid), helper, |listed| listed && untold_rows(&sd));
    }
}

/// `rung_writes`' stop arms call this: the end of a turn, or of a helper, flushes its pending checks and ends the turn
/// for same-turn hint-change tracking. A helper's rows, those it has and those that land from here on, are its parent's.
pub fn settle_stop(global_dir: &Path, s: &crate::settle::Settlement) {
    let text = |key: &str| s.payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (sid, agent) = (text("session_id"), text("agent_id"));
    let ends = match s.event {
        crate::Event::Stop => true,
        crate::Event::SubagentStop => !agent.is_empty(),
        _ => false,
    };
    if !ends || sid.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, &owner_key(sid, agent));
    clear_turn_hints(&sd);
    if !agent.is_empty() {
        let parent = session_dir(global_dir, sid);
        let mark = serde_json::json!({"parent": parent.to_string_lossy(), "helper": agent}).to_string();
        owe_helper(&parent, agent, |_| {
            let _ = atomic_write_no_sync(&sd.join(ENDED_MARK), mark.as_bytes(), 0o600);
            untold_rows(&sd)
        });
    }
    flush(global_dir, &s.payload);
}

