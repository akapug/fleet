//! Slice C3 work passes (part 2): saiddone, retrocomplete, waits, leftovers, discards, conflict.

use super::{clip_str, flag_str, format_span};
use fleetd_infra::time::age_m_dh;
use fleetd_infra::json::{decode, encode};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

// ============================================================================
// 7. saiddone (fleetd/bones/saiddone.py)
// ============================================================================

#[derive(Clone, Debug, Default)]
pub struct PromiseItem {
    pub sentence: Option<String>,
    pub state: Option<String>,
    pub at: Option<f64>,
    pub started_at: Option<f64>,
    pub turns_later: Option<i64>,
    pub turn: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct SaidDoneState {
    pub seats: BTreeMap<String, BTreeMap<String, PromiseItem>>,
    pub due: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SaidDoneTally {
    pub made: usize,
    pub same: usize,
    pub later: usize,
    pub median: Option<f64>,
    pub waiting: usize,
    pub never: usize,
    pub plan: usize,
}

pub fn apply_saiddone_line(state: &mut SaidDoneState, line: &str, now: f64, window_s: f64) -> bool {
    let Ok(row) = decode::<Value>(line.as_bytes()) else {
        return false;
    };
    let (Some(kind), Some(id), Some(seat), Some(at)) = (
        row.get("kind").and_then(Value::as_str),
        row.get("id").and_then(Value::as_str),
        row.get("seat").and_then(Value::as_str),
        fleetd_infra::json::py_float(row.get("at")).filter(|t| t.is_finite()),
    ) else {
        return false;
    };
    if (now - at) > window_s {
        return false;
    }
    let seat_map = state.seats.entry(seat.to_string()).or_default();
    match kind {
        "said" => {
            let item = seat_map.entry(id.to_string()).or_default();
            item.sentence = row.get("sentence").and_then(Value::as_str).map(str::to_owned);
            item.state = row.get("state").and_then(Value::as_str).map(str::to_owned);
            item.at = Some(at);
            item.turn = row.get("turn").and_then(Value::as_i64);
            true
        }
        "started" => {
            let item = seat_map.entry(id.to_string()).or_default();
            item.started_at = Some(at);
            item.turns_later = row.get("turns_later").and_then(Value::as_i64);
            true
        }
        "due" => {
            state.due.insert(id.to_string(), row);
            true
        }
        _ => false,
    }
}

pub fn tally_saiddone(items: &BTreeMap<String, PromiseItem>, since: f64) -> SaidDoneTally {
    let rows: Vec<&PromiseItem> = items
        .values()
        .filter(|i| i.at.is_some_and(|a| a >= since) && i.state.is_some())
        .collect();
    let later: Vec<&PromiseItem> = rows
        .iter()
        .copied()
        .filter(|i| i.started_at.is_some() && i.state.as_deref() != Some("started"))
        .collect();
    let mut turns: Vec<i64> = later.iter().filter_map(|i| i.turns_later).collect();
    turns.sort_unstable();
    let median = if turns.is_empty() {
        None
    } else if turns.len() % 2 == 1 {
        Some(turns[turns.len() / 2] as f64)
    } else {
        let mid = turns.len() / 2;
        Some((turns[mid - 1] as f64 + turns[mid] as f64) / 2.0)
    };
    SaidDoneTally {
        made: rows.iter().filter(|i| i.state.as_deref() != Some("plan")).count(),
        same: rows.iter().filter(|i| i.state.as_deref() == Some("started")).count(),
        later: later.len(),
        median,
        waiting: rows
            .iter()
            .filter(|i| i.state.as_deref() == Some("waiting") && i.started_at.is_none())
            .count(),
        never: rows
            .iter()
            .filter(|i| i.state.as_deref() == Some("unstarted") && i.started_at.is_none())
            .count(),
        plan: rows.iter().filter(|i| i.state.as_deref() == Some("plan")).count(),
    }
}

pub fn saiddone_due_text(turns: i64, sentence: &str, width: usize) -> String {
    format!(
        "[fleet said-versus-done] {} turns ago you said: \"{}\"; no act in that turn or since has started it. Start it, hand it to a seat, or say it is dropped.",
        turns,
        clip_str(sentence, width)
    )
}

// ============================================================================
// 8. retrocomplete (fleetd/bones/retrocomplete.py)
// ============================================================================

pub fn norm_relpath(path: &str) -> Result<String, String> {
    let raw = path.trim().replace('\\', "/");
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('~') {
        return Err(format!("artifact path must be a non-empty repo-relative path, got '{path}'"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(format!("artifact path escapes repository root: '{path}'"));
            }
        } else {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        return Err(format!("artifact path escapes repository root: '{path}'"));
    }
    Ok(parts.join("/"))
}

pub fn extract_scope_from_text(text: &str, path: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    if path.to_ascii_lowercase().ends_with(".json") {
        let doc: Value = decode(text.as_bytes()).ok()?;
        let s = doc.get("scope")?.as_str()?.trim().to_ascii_lowercase();
        return (!s.is_empty()).then_some(s);
    }
    for line in text.lines().take(30) {
        let trimmed = line
            .trim()
            .trim_start_matches("<!--")
            .trim_end_matches("-->")
            .trim()
            .trim_start_matches('#')
            .trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("scope") {
                let s = v.trim().to_ascii_lowercase();
                if !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
                {
                    return Some(s);
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeConflict {
    pub scope: String,
    pub artifacts: Vec<String>,
    pub why: String,
}

pub fn lint_same_scope(
    files: &BTreeMap<String, String>,
    scope_filter: Option<&str>,
    original_artifact: Option<&str>,
    side_artifacts: &[String],
) -> Vec<ScopeConflict> {
    let want_scope = scope_filter.map(|s| s.trim().to_ascii_lowercase());
    let mut by_scope: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (path, content) in files {
        if let Some(sc) = extract_scope_from_text(content, path) {
            if want_scope.as_deref().is_none_or(|w| w == sc) {
                by_scope.entry(sc).or_default().insert(path.clone());
            }
        }
    }
    let mut conflicts = Vec::new();
    for (sc, arts) in by_scope {
        if arts.len() >= 2 {
            let list: Vec<String> = arts.into_iter().collect();
            conflicts.push(ScopeConflict {
                why: format!(
                    "multiple artifacts claim scope '{}': {}",
                    sc,
                    list.join(", ")
                ),
                scope: sc,
                artifacts: list,
            });
        }
    }
    if let Some(orig) = original_artifact {
        let remaining: Vec<String> = side_artifacts
            .iter()
            .filter(|s| s.as_str() != orig && files.contains_key(*s))
            .cloned()
            .collect();
        if !remaining.is_empty() {
            let mut arts = vec![orig.to_string()];
            arts.extend(remaining.clone());
            conflicts.push(ScopeConflict {
                scope: want_scope.unwrap_or_else(|| "side-artifact".into()),
                why: format!(
                    "duplicate side artifact(s) still exist beside {}: {}",
                    orig,
                    remaining.join(", ")
                ),
                artifacts: arts,
            });
        }
    }
    conflicts
}

pub const RETRO_SUB: &str = "timer:kernel:sub:retro-complete-open";
pub const RETRO_REMEDY: &str = "retro-complete-digest";
/// gen3 retrocomplete.DEFAULT_DEADLINE_S: a claimer has 12 h to touch the original artifact.
pub const RETRO_DEADLINE_S: f64 = 12.0 * 3600.0;

const RETRO_CACHE_CAP: usize = 32;
const RETRO_PROBE_BYTES: usize = 64;

type RetroStamp = (u64, u64, u64, i128, i128, u32);

#[derive(Clone, Default)]
struct RetroData {
    opened: BTreeMap<String, Value>,
    closed: BTreeMap<String, Value>,
}

struct RetroCacheEntry {
    stamp: RetroStamp,
    parsed_end: u64,
    tail_probe: Vec<u8>,
    base: RetroData,
    effective: Arc<RetroData>,
}

static RETRO_CACHE: OnceLock<Mutex<Vec<(PathBuf, RetroCacheEntry)>>> = OnceLock::new();

fn retro_stamp(meta: &std::fs::Metadata) -> RetroStamp {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode())
}

fn fold_retro_bytes(data: &mut RetroData, raw: &[u8]) {
    for line in String::from_utf8_lossy(raw).lines() {
        let Ok(row) = decode::<Value>(line.trim().as_bytes()) else { continue };
        let Some(id) = row["id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned) else { continue };
        match row["kind"].as_str() {
            Some("open") if row["claimer"].is_string() && row["artifact"].is_string() => {
                data.opened.insert(id, row);
            }
            Some("closed") if row["sha"].as_str().is_some_and(|s| !s.is_empty()) => {
                data.closed.insert(id, row);
            }
            _ => {}
        }
    }
}

fn evict_retro(path: &Path) {
    if let Some(cache) = RETRO_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn put_retro(path: PathBuf, entry: RetroCacheEntry) {
    let cache = RETRO_CACHE.get_or_init(Default::default);
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, _)| p != &path);
    while held.len() >= RETRO_CACHE_CAP {
        held.remove(0);
    }
    held.push((path, entry));
}

fn read_retro_delta(
    ledger: &Path,
    prev_stamp: RetroStamp,
    prev_end: u64,
    prev_probe: &[u8],
) -> io::Result<Option<(RetroStamp, bool, Vec<u8>)>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(ledger, &mut opts, true)?;
    let before = fh.metadata()?;
    if !before.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if before.dev() != prev_stamp.0
        || before.ino() != prev_stamp.1
        || before.len() <= prev_stamp.2
        || before.len() < prev_end
    {
        return Ok(None);
    }
    let probe_len = prev_probe.len();
    let Some(read_start) = prev_end.checked_sub(probe_len as u64) else {
        return Ok(None);
    };
    let delta_total = before.len().saturating_sub(read_start);
    let Ok(need) = usize::try_from(delta_total) else {
        return Ok(None);
    };
    fh.seek(SeekFrom::Start(read_start))?;
    let mut buf = Vec::with_capacity(need);
    Read::by_ref(&mut fh).take(delta_total).read_to_end(&mut buf)?;
    if buf.len() != need || &buf[..probe_len] != prev_probe {
        return Ok(None);
    }
    let before_stamp = retro_stamp(&before);
    let stable = fh
        .metadata()
        .ok()
        .is_some_and(|m| m.is_file() && retro_stamp(&m) == before_stamp);
    Ok(Some((before_stamp, stable, buf)))
}

fn load_retro_full(ledger: &Path) -> io::Result<Arc<RetroData>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(ledger, &mut opts, true)?;
    let before = fh.metadata()?;
    if !before.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let before_stamp = retro_stamp(&before);
    let mut raw = Vec::new();
    fh.read_to_end(&mut raw)?;
    let stable = fh
        .metadata()
        .ok()
        .is_some_and(|m| m.is_file() && retro_stamp(&m) == before_stamp && raw.len() as u64 == m.len());
    let parsed_end = raw.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    let mut base = RetroData::default();
    if parsed_end > 0 {
        fold_retro_bytes(&mut base, &raw[..parsed_end]);
    }
    let effective = if parsed_end < raw.len() {
        let mut eff = base.clone();
        fold_retro_bytes(&mut eff, &raw[parsed_end..]);
        Arc::new(eff)
    } else {
        Arc::new(base.clone())
    };
    if stable {
        let probe_take = parsed_end.min(RETRO_PROBE_BYTES);
        let tail_probe = raw[parsed_end - probe_take..parsed_end].to_vec();
        put_retro(
            ledger.to_path_buf(),
            RetroCacheEntry {
                stamp: before_stamp,
                parsed_end: parsed_end as u64,
                tail_probe,
                base,
                effective: Arc::clone(&effective),
            },
        );
    }
    Ok(effective)
}

fn retro_state_arc(ledger: &Path) -> Arc<RetroData> {
    let meta = match std::fs::symlink_metadata(ledger) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            evict_retro(ledger);
            return Arc::new(RetroData::default());
        }
    };
    let stamp = retro_stamp(&meta);
    let cache = RETRO_CACHE.get_or_init(Default::default);
    let append_candidate = {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == ledger) {
            if held[pos].1.stamp == stamp {
                let ans = Arc::clone(&held[pos].1.effective);
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return ans;
            }
            let e = &held[pos].1;
            if e.stamp.0 == stamp.0
                && e.stamp.1 == stamp.1
                && stamp.2 > e.stamp.2
                && e.parsed_end > 0
                && !e.tail_probe.is_empty()
                && e.parsed_end <= stamp.2
            {
                Some((e.stamp, e.parsed_end, e.tail_probe.clone(), e.base.clone()))
            } else {
                held.remove(pos);
                None
            }
        } else {
            None
        }
    };
    if let Some((prev_stamp, prev_end, prev_probe, mut base)) = append_candidate {
        match read_retro_delta(ledger, prev_stamp, prev_end, &prev_probe) {
            Ok(Some((after_stamp, stable, buf))) => {
                let probe_len = prev_probe.len();
                let appended = &buf[probe_len..];
                let delta_end = appended.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
                if delta_end > 0 {
                    fold_retro_bytes(&mut base, &appended[..delta_end]);
                }
                let effective = if delta_end < appended.len() {
                    let mut eff = base.clone();
                    fold_retro_bytes(&mut eff, &appended[delta_end..]);
                    Arc::new(eff)
                } else {
                    Arc::new(base.clone())
                };
                if stable {
                    let new_end = prev_end + delta_end as u64;
                    let prefix_end = probe_len + delta_end;
                    let probe_take = prefix_end.min(RETRO_PROBE_BYTES);
                    let tail_probe = buf[prefix_end - probe_take..prefix_end].to_vec();
                    put_retro(
                        ledger.to_path_buf(),
                        RetroCacheEntry {
                            stamp: after_stamp,
                            parsed_end: new_end,
                            tail_probe,
                            base,
                            effective: Arc::clone(&effective),
                        },
                    );
                }
                return effective;
            }
            Ok(None) => {}
            Err(_) => {
                evict_retro(ledger);
                return Arc::new(RetroData::default());
            }
        }
    }
    match load_retro_full(ledger) {
        Ok(data) => data,
        Err(_) => {
            evict_retro(ledger);
            Arc::new(RetroData::default())
        }
    }
}

/// gen3 retrocomplete load_state: `<global>/.state/retro-complete.jsonl` folded into ({id: open row}, {id: close row}).
pub fn retro_state(ledger: &Path) -> (BTreeMap<String, Value>, BTreeMap<String, Value>) {
    let data = retro_state_arc(ledger);
    (data.opened.clone(), data.closed.clone())
}

/// gen3 retrocomplete query: `fleet q retro-complete [--seat S] [--all]`.
pub fn retro_query(ledger: &Path, args: &[String]) -> Vec<String> {
    let (opened, closed) = retro_state(ledger);
    let all = args.iter().any(|a| a == "--all");
    let seat = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1)).map(|s| s.to_lowercase());
    let mut rows: Vec<(&String, &Value)> = opened.iter().collect();
    rows.sort_by(|a, b| a.1["at"].as_f64().unwrap_or(0.0).total_cmp(&b.1["at"].as_f64().unwrap_or(0.0)));
    let mut out = Vec::new();
    for (oid, rec) in rows {
        let claimer = rec["claimer"].as_str().unwrap_or("");
        if seat.as_deref().is_some_and(|s| claimer.to_lowercase() != s) { continue; }
        let done = closed.get(oid);
        if done.is_some() && !all { continue; }
        let status = done.map_or("open".to_string(), |d| {
            let sha = d["sha"].as_str().unwrap_or("");
            format!("closed {} by @{}", &sha[..sha.len().min(12)], d["by"].as_str().filter(|b| !b.is_empty()).unwrap_or(claimer))
        });
        let scope = rec["scope"].as_str().map_or(String::new(), |s| format!(" scope={s}"));
        out.push(format!("retro-complete/{oid}  owner {claimer}  {status}  artifact={}{scope}  ({})", rec["artifact"].as_str().unwrap_or(""), rec["anchor"].as_str().unwrap_or("as-prevent")));
    }
    if out.is_empty() { vec!["no open retro-complete obligations".into()] } else { out }
}

struct RetroOpen {
    ledger: PathBuf,
    opener: crate::Opener,
}

impl crate::clock::Body for RetroOpen {
    /// gen3 retro-complete-open: each open id not closed is held as obligation `retro-complete/<id>` on its claimer, due
    /// 12 h after it opened, kept when breached, discharged by a close row touching its original artifact.
    fn run(&mut self, _ctx: &mut crate::clock::Ctx) -> crate::clock::Outcome {
        let data = retro_state_arc(&self.ledger);
        let mut changed = false;
        for (oid, rec) in data.opened.iter().filter(|(id, _)| !data.closed.contains_key(*id)) {
            let claimer = rec["claimer"].as_str().unwrap_or("").to_string();
            let artifact = rec["artifact"].as_str().unwrap_or("").to_string();
            let at = rec["at"].as_f64().unwrap_or_else(|| crate::kernel::secs(crate::clock::now_system_time()));
            let scope = rec["scope"].as_str().map_or(String::new(), |s| format!(" (scope {s})"));
            let (ledger, id) = (self.ledger.clone(), oid.clone());
            let discharge: crate::kernel::Discharge = Box::new(move |_| {
                Ok(retro_state_arc(&ledger).closed.get(&id).map(|d| {
                    let sha = d["sha"].as_str().unwrap_or("");
                    format!("closed by {} touching {} (by @{})", &sha[..sha.len().min(12)], d["artifact"].as_str().unwrap_or(""), d["by"].as_str().filter(|b| !b.is_empty()).unwrap_or(""))
                }))
            });
            let ob = crate::kernel::Obligation {
                id: format!("retro-complete/{oid}"),
                owner: claimer.clone(),
                deadline: crate::clock::safe_system_time((at + RETRO_DEADLINE_S).max(0.0)),
                remedy: RETRO_REMEDY.into(),
                args: json!({"id": oid, "claimer": claimer, "artifact": artifact, "scope": rec["scope"]}),
                why: format!("retro-complete ({}): update original artifact {artifact}{scope} and remove any same-scope side artifact", rec["anchor"].as_str().unwrap_or("as-prevent")),
                keep_breached: true,
                revisable: None,
                inputs: vec![crate::clock::Input::File(self.ledger.clone())],
                discharge,
            };
            changed |= self.opener.obligate(ob).unwrap_or(false);
        }
        if changed { crate::clock::Outcome::Changed } else { crate::clock::Outcome::Unchanged }
    }
}

struct RetroView(std::path::PathBuf);

impl crate::clock::Body for RetroView {
    fn run(&mut self, _ctx: &mut crate::clock::Ctx) -> crate::clock::Outcome {
        crate::clock::Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(retro_query(&self.0, args))
    }
}

/// gen3 retrocomplete.mount: subscription `retro-complete-open` on the ledger, remedy `retro-complete-digest`, and the
/// projection `fleet q retro-complete`.
pub fn mount_retro(bones: &crate::Bones) -> Result<(), String> {
    let ledger = bones.state_root().join(".state").join("retro-complete.jsonl");
    bones.remedy(RETRO_REMEDY, true, Box::new(|b: &crate::kernel::Breach| {
        crate::kernel::Answer::Done(format!("breached unclosed; kept as duty on {} until verified sha touches {}", b.owner,
            b.args["artifact"].as_str().filter(|a| !a.is_empty()).unwrap_or("original artifact")))
    }))?;
    let body = Box::new(RetroOpen { ledger: ledger.clone(), opener: bones.opener() });
    let doc = "each open retro-complete (as-prevent) row held as an obligation on its claimer".to_string();
    bones.mount(RETRO_SUB, crate::clock::Mount { inputs: vec![crate::clock::Input::File(ledger.clone())], due_in: None, at_start: true, doc, body })?;
    let doc = "retro-complete (as-prevent) obligations opened by store miss or owner correction [--seat S] [--all]".to_string();
    bones.project("retro-complete", 5, crate::clock::Mount { inputs: Vec::new(), due_in: None, at_start: false, doc, body: Box::new(RetroView(ledger)) })
}

// ============================================================================
// 9. waits (fleetd/bones/waits.py)
// ============================================================================

pub const WAIT_TERMINAL: [&str; 4] = ["SUCCEEDED", "FAILED", "UNKNOWN", "CANCELLED"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaitRow {
    pub class: String,
    pub seat: Option<String>,
    pub what: String,
    pub age_s: Option<f64>,
    pub why: Option<String>,
}

fn wait_row(
    class: &str,
    seat: Option<String>,
    what: String,
    age_s: Option<f64>,
    why: Option<String>,
) -> WaitRow {
    WaitRow {
        class: class.to_string(),
        seat,
        what,
        age_s,
        why,
    }
}

pub fn job_waits(jobs: &BTreeMap<String, Value>, now: f64) -> Vec<WaitRow> {
    let mut out = Vec::new();
    for (key, job) in jobs {
        let Some(obj) = job.as_object() else { continue };
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("?");
        if obj.get("done").and_then(Value::as_bool).unwrap_or(false)
            || WAIT_TERMINAL.contains(&state)
        {
            continue;
        }
        let age = obj.get("created").and_then(Value::as_f64).map(|c| now - c);
        let serves = obj.get("serves").and_then(Value::as_object);
        let seat = serves
            .and_then(|s| s.get("seat"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let why = if age.is_none() {
            Some("the job record carries no created time".into())
        } else if seat.is_none() {
            let served = serves
                .and_then(|s| s.get("pass"))
                .and_then(Value::as_str)
                .unwrap_or("no pass");
            Some(format!("the job serves {served}, not a seat"))
        } else {
            None
        };
        let what_head = match obj.get("kind").and_then(Value::as_str) {
            Some(k) if !k.is_empty() => format!("{key} ({k})"),
            _ => key.clone(),
        };
        out.push(wait_row(
            "fab-job",
            seat,
            format!("{what_head}, {state}"),
            age,
            why,
        ));
    }
    out
}

pub fn land_waits(rows: Option<&[Value]>) -> Vec<WaitRow> {
    let Some(rows) = rows else {
        return vec![wait_row(
            "land",
            None,
            "-".into(),
            None,
            Some("the measured checkout is not found, so no land marker is read".into()),
        )];
    };
    rows.iter()
        .map(|r| {
            let age = r.get("age_s").and_then(Value::as_f64);
            let why = if age.is_some() {
                "the land marker names the lane, not the seat"
            } else {
                "the land marker carries no age"
            };
            let lane = r.get("lane").and_then(Value::as_str).unwrap_or("?");
            let st = r.get("state").and_then(Value::as_str).unwrap_or("?");
            wait_row("land", None, format!("{lane} ({st})"), age, Some(why.into()))
        })
        .collect()
}

pub fn gate_waits(rows: &[Value], now: f64, hours: f64) -> Vec<WaitRow> {
    let cut = now - hours * 3600.0;
    let mut dispatched: BTreeMap<String, &Value> = BTreeMap::new();
    let mut closed: BTreeSet<String> = BTreeSet::new();
    for r in rows {
        let Some(job) = r.get("job").and_then(Value::as_str) else {
            continue;
        };
        match r.get("event").and_then(Value::as_str) {
            Some("gate-job") => {
                if let Some(ts) = r.get("ts").and_then(Value::as_f64) {
                    if ts >= cut {
                        dispatched.insert(job.to_string(), r);
                    }
                }
            }
            Some("gate-import" | "gate-client-lost") => {
                closed.insert(job.to_string());
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (job, r) in dispatched {
        if closed.contains(&job) {
            continue;
        }
        let age = r.get("ts").and_then(Value::as_f64).map(|ts| now - ts);
        let repo = r
            .get("repo")
            .or_else(|| r.get("cwd"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let why = if age.is_some() {
            "the gate record names the checkout, not the seat"
        } else {
            "the gate record carries no dispatch time"
        };
        out.push(wait_row(
            "gate",
            None,
            format!("{job} ({repo})"),
            age,
            Some(why.into()),
        ));
    }
    out
}

pub type SeatLaneRows = (String, Option<Vec<Value>>, Option<String>);

pub fn lane_waits(seat_rows: &[SeatLaneRows]) -> Vec<WaitRow> {
    let mut out = Vec::new();
    for (seat, rows, why) in seat_rows {
        if let Some(w) = why {
            out.push(wait_row(
                "lane",
                Some(seat.clone()),
                "-".into(),
                None,
                Some(format!("the lane ledger did not read {seat}: {w}")),
            ));
            continue;
        }
        for r in rows.iter().flatten() {
            if r.get("running").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let age = r.get("age_min").and_then(Value::as_f64).map(|m| m * 60.0);
            let name = r
                .get("label")
                .or_else(|| r.get("branch"))
                .or_else(|| r.get("agent"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let st = r.get("state").and_then(Value::as_str).unwrap_or("running");
            out.push(wait_row(
                "lane",
                Some(seat.clone()),
                format!("{name} ({st})"),
                age,
                age.is_none()
                    .then(|| "the lane row carries no age".to_string()),
            ));
        }
    }
    out
}

pub fn collect_waits(
    now: f64,
    jobs: Option<&BTreeMap<String, Value>>,
    lands: Option<&[Value]>,
    gates: Option<&[Value]>,
    lanes: Option<&[SeatLaneRows]>,
    why: &BTreeMap<String, String>,
    gate_hours: f64,
) -> Vec<WaitRow> {
    let mut out = Vec::new();
    match jobs {
        Some(j) => out.extend(job_waits(j, now)),
        None => out.push(wait_row(
            "fab-job",
            None,
            "-".into(),
            None,
            Some(
                why.get("fab-job")
                    .cloned()
                    .unwrap_or_else(|| "the land meter is not mounted, so no fab job record is read".into()),
            ),
        )),
    }
    match lands {
        Some(l) => out.extend(land_waits(Some(l))),
        None => out.push(wait_row(
            "land",
            None,
            "-".into(),
            None,
            Some(
                why.get("land")
                    .cloned()
                    .unwrap_or_else(|| "the lands projection is not mounted, so no land marker is read".into()),
            ),
        )),
    }
    match gates {
        Some(g) => out.extend(gate_waits(g, now, gate_hours)),
        None => out.push(wait_row(
            "gate",
            None,
            "-".into(),
            None,
            Some(
                why.get("gate")
                    .cloned()
                    .unwrap_or_else(|| "the gate record did not read".into()),
            ),
        )),
    }
    match lanes {
        Some(l) => out.extend(lane_waits(l)),
        None => out.push(wait_row(
            "lane",
            None,
            "-".into(),
            None,
            Some(
                why.get("lane")
                    .cloned()
                    .unwrap_or_else(|| "the lane ledger is not mounted, so no lane is read".into()),
            ),
        )),
    }
    out
}

pub fn rank_waits(waits: &[WaitRow], min_s: f64) -> Vec<WaitRow> {
    let mut measured: Vec<WaitRow> = waits
        .iter()
        .filter(|w| w.age_s.is_some_and(|a| a >= min_s))
        .cloned()
        .collect();
    measured.sort_by(|a, b| {
        b.age_s
            .unwrap_or(0.0)
            .total_cmp(&a.age_s.unwrap_or(0.0))
    });
    let unknown: Vec<WaitRow> = waits.iter().filter(|w| w.age_s.is_none()).cloned().collect();
    measured.extend(unknown);
    measured
}

pub fn serve_waits(waits: &[WaitRow], args: &[String], now: f64, default_min_s: f64) -> (Vec<String>, i32) {
    let mut min_s = default_min_s;
    if let Some(val) = flag_str(args, "--min") {
        match val.parse::<f64>() {
            Ok(v) => min_s = v,
            Err(_) => return (vec!["fleet q waits: --min takes seconds".into()], 2),
        }
    }
    let rows = rank_waits(waits, min_s);
    if args.iter().any(|a| a == "--json") {
        let doc = json!({"at": now, "min_s": min_s, "waits": rows});
        return (
            vec![String::from_utf8_lossy(&encode(&doc).unwrap_or_default()).into_owned()],
            0,
        );
    }
    let min_age = age_m_dh(min_s);
    if rows.is_empty() {
        return (vec![format!("waits over {min_age}: none")], 0);
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for w in &rows {
        *counts.entry(w.class.as_str()).or_insert(0) += 1;
    }
    let classes = ["fab-job", "land", "gate", "lane"]
        .iter()
        .filter_map(|k| counts.get(k).map(|c| format!("{k} {c}")))
        .collect::<Vec<_>>()
        .join(", ");
    let longest = rows
        .iter()
        .find_map(|w| w.age_s)
        .map_or_else(|| "UNKNOWN".to_string(), age_m_dh);
    let mut out = vec![
        format!(
            "waits over {min_age}: {} ({classes}); longest {longest}",
            rows.len()
        ),
        format!("  {:<8} {:<34} {:<8} {}", "class", "seat", "age", "what"),
    ];
    for w in &rows {
        let seat: String = w
            .seat
            .as_deref()
            .unwrap_or("UNKNOWN")
            .chars()
            .take(34)
            .collect();
        let age = w.age_s.map_or_else(|| "UNKNOWN".to_string(), age_m_dh);
        let tail = w
            .why
            .as_deref()
            .map_or(String::new(), |y| format!("  ({y})"));
        let what = if w.what.is_empty() { "-" } else { &w.what };
        out.push(format!("  {:<8} {:<34} {:<8} {}{}", w.class, seat, age, what, tail));
    }
    (out, 0)
}

// ============================================================================
// 10. leftovers (fleetd/bones/leftovers.py)
// ============================================================================

#[derive(Clone, Debug)]
pub struct LeftoversConfig {
    pub hung_stdin_s: f64,
    pub orphan_s: f64,
    pub probe_s: f64,
    pub pane_idle_s: f64,
    pub shells: BTreeSet<String>,
    pub agent_names: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub sid: u32,
    pub start: u64,
    pub comm: String,
    pub argv: Vec<String>,
    pub age_s: f64,
    pub seat: Option<String>,
    pub is_agent: bool,
    pub syscall: Vec<String>,
    pub fd0: Option<String>,
    pub fd1: Option<String>,
    pub fd1_size: Option<u64>,
    pub scratch_session: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PaneEntry {
    pub handle: String,
    pub title: String,
    pub leader: u32,
    pub shell: bool,
    pub alive: bool,
    pub orphaned: bool,
    pub claimed: bool,
    pub last_output_s: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftoverItem {
    pub key: String,
    pub pattern: String,
    pub pid: u32,
    pub owner: Option<String>,
    pub act: String,
    pub why: String,
}

pub fn find_leftover_candidates(
    table: &BTreeMap<u32, ProcEntry>,
    cfg: &LeftoversConfig,
    panes: &[PaneEntry],
) -> Vec<LeftoverItem> {
    let mut out = Vec::new();
    // 1. hung-stdin
    for row in table.values() {
        let Some(seat) = &row.seat else { continue };
        if row.is_agent || row.age_s < cfg.hung_stdin_s || row.syscall.len() < 2 {
            continue;
        }
        if row.syscall[0] != "0"
            || (row.syscall[1] != "0x0" && row.syscall[1] != "0")
            || !row.fd0.as_deref().is_some_and(|s| s.starts_with("socket:"))
        {
            continue;
        }
        let mut cur = Some(row);
        let mut output: Option<&ProcEntry> = None;
        let mut found_agent = false;
        let mut seen = BTreeSet::new();
        while let Some(r) = cur {
            if !seen.insert(r.pid) {
                break;
            }
            if r.is_agent {
                found_agent = true;
                break;
            }
            if output.is_none() && r.fd1_size.is_some() {
                output = Some(r);
            }
            cur = table.get(&r.ppid);
        }
        if found_agent {
            if let Some(o) = output.filter(|o| o.fd1_size == Some(0)) {
                out.push(LeftoverItem {
                    key: format!("hung-stdin/{}@{}", row.pid, row.start),
                    pattern: "hung-stdin".into(),
                    pid: row.pid,
                    owner: Some(seat.clone()),
                    act: "stop".into(),
                    why: format!(
                        "blocked in read(0) on the harness's stdin socket for {} with its output file {} empty: it can never finish",
                        format_span(row.age_s),
                        o.fd1.as_deref().unwrap_or("?")
                    ),
                });
            }
        }
    }
    // 2. orphan-script
    for row in table.values() {
        let reparented = row.ppid == 1
            || table
                .get(&row.ppid)
                .is_some_and(|p| p.comm == "systemd");
        if !reparented || row.is_agent || row.age_s < cfg.orphan_s {
            continue;
        }
        if let Some(sess) = &row.scratch_session {
            out.push(LeftoverItem {
                key: format!("orphan-script/{}@{}", row.pid, row.start),
                pattern: "orphan-script".into(),
                pid: row.pid,
                owner: row.seat.clone(),
                act: "stop".into(),
                why: format!(
                    "reparented script in session {sess}, running {}",
                    format_span(row.age_s)
                ),
            });
        }
    }
    // 3. idle-shell-pane
    for p in panes {
        if p.claimed || !p.shell || !p.alive || p.orphaned || p.last_output_s < cfg.pane_idle_s {
            continue;
        }
        let Some(lead) = table.get(&p.leader) else {
            continue;
        };
        let members = table.values().filter(|r| r.sid == lead.sid).count();
        if members == 1 && cfg.shells.contains(&lead.comm) {
            out.push(LeftoverItem {
                key: format!("idle-shell-pane/{}@{}", p.handle, p.leader),
                pattern: "idle-shell-pane".into(),
                pid: p.leader,
                owner: None,
                act: "close".into(),
                why: format!(
                    "a bare shell, no seat claims it, its session holds nothing else, silent {}",
                    format_span(p.last_output_s)
                ),
            });
        }
    }
    out
}

// ============================================================================
// 11. discards (fleetd/bones/discards.py)
// ============================================================================

#[derive(Clone, Debug)]
pub struct DiscardConfig {
    pub sustained_s: f64,
    pub psi_pct: f64,
    pub fstrim_sustained_s: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceStat {
    pub completed: u64,
    pub merged: u64,
    pub io_in_flight: u64,
}

#[derive(Clone, Debug)]
pub struct DiscardSample {
    pub at: f64,
    pub supported: bool,
    pub devices: BTreeMap<String, DeviceStat>,
    pub psi_io: Option<f64>,
    pub fstrim_state: Option<String>,
    pub fstrim_started: Option<String>,
    pub fstrim_why: Option<String>,
    pub why: BTreeMap<String, String>,
    pub storm_since: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscardVerdict {
    pub item: String,
    pub state: String,
    pub reading: String,
    pub bar: String,
}

pub fn parse_psi_io(text: &str) -> Result<f64, String> {
    for line in text.lines() {
        if line.starts_with("some ") {
            for word in line.split_whitespace() {
                if let Some(raw) = word.strip_prefix("avg60=") {
                    if let Ok(v) = raw.parse::<f64>() {
                        if (0.0..=100.0).contains(&v) {
                            return Ok(v);
                        }
                    }
                }
            }
        }
    }
    Err("no valid io some avg60".into())
}

pub fn parse_block_stat(text: &str) -> Option<DeviceStat> {
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() < 15 {
        return None;
    }
    Some(DeviceStat {
        completed: fields[11].parse().ok()?,
        merged: fields[12].parse().ok()?,
        io_in_flight: fields[8].parse().ok()?,
    })
}

/// Parse systemd's English UTC ExecMainStartTimestamp (`"Mon 2025-11-24 16:00:00 UTC"`) -> epoch.
pub fn parse_utc_start(text: &str) -> Option<f64> {
    let body = text.strip_suffix(" UTC")?;
    let mut parts = body.split_whitespace();
    let _dow = parts.next()?;
    let date = parts.next()?;
    let time = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    UtcTimestamp::parse_iso_utc(&format!("{date}T{time}Z")).map(UtcTimestamp::as_unix_f64)
}

pub fn discards_progressing(before: Option<&DiscardSample>, current: &DiscardSample) -> bool {
    let Some(prev) = before else { return false };
    current.devices.iter().any(|(name, row)| {
        prev.devices
            .get(name)
            .is_some_and(|old| row.completed > old.completed)
    })
}

pub fn discard_bar(cfg: &DiscardConfig) -> String {
    format!(
        "discard storm >={} with IO some >={}%; fstrim activating >={}",
        format_span(cfg.sustained_s),
        cfg.psi_pct,
        format_span(cfg.fstrim_sustained_s)
    )
}

pub fn discard_item(
    cfg: &DiscardConfig,
    before: Option<&DiscardSample>,
    current: &mut DiscardSample,
) -> Option<DiscardVerdict> {
    if !current.supported {
        return None;
    }
    let bar = discard_bar(cfg);
    if current.fstrim_state.as_deref() == Some("activating") {
        if let Some(start_text) = current.fstrim_started.as_deref() {
            if let Some(start_ts) = parse_utc_start(start_text) {
                let age = current.at - start_ts;
                if age >= cfg.fstrim_sustained_s {
                    let trimmed = start_text.strip_suffix(" UTC").unwrap_or(start_text);
                    return Some(DiscardVerdict {
                        item: "discard/fstrim activity".into(),
                        state: "broken".into(),
                        reading: format!(
                            "fstrim activating for {} (started {} UTC)",
                            format_span(age),
                            trimmed
                        ),
                        bar,
                    });
                }
            }
        }
    }
    let active = before.is_some() && discards_progressing(before, current) && current.psi_io.is_some();
    current.storm_since = None;
    if active && current.psi_io.is_some_and(|p| p >= cfg.psi_pct) {
        if let Some(prev) = before {
            current.storm_since = Some(prev.storm_since.unwrap_or(prev.at));
        }
    }
    if active {
        if let Some(since) = current.storm_since {
            let age = current.at - since;
            if age >= cfg.sustained_s {
                let mut advanced = Vec::new();
                if let Some(prev) = before {
                    for (name, row) in &current.devices {
                        if let Some(old) = prev.devices.get(name) {
                            if row.completed > old.completed {
                                advanced.push(format!(
                                    "{name} +{} completed discards",
                                    row.completed - old.completed
                                ));
                            }
                        }
                    }
                }
                let actor = match current.fstrim_state.as_deref() {
                    Some("active" | "activating") => "fstrim",
                    _ => "discard storm",
                };
                return Some(DiscardVerdict {
                    item: "discard/fstrim activity".into(),
                    state: "broken".into(),
                    reading: format!(
                        "{actor} for at least {}: {}; IO some avg60={:.1}%; {bar}",
                        format_span(age),
                        advanced.join(", "),
                        current.psi_io.unwrap_or(0.0)
                    ),
                    bar,
                });
            }
        }
    }
    if current.psi_io.is_none()
        || current.devices.is_empty()
        || !current.why.is_empty()
        || current.fstrim_why.is_some()
    {
        let explanation = current
            .fstrim_why
            .clone()
            .or_else(|| {
                (!current.why.is_empty()).then(|| {
                    current
                        .why
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                })
            })
            .unwrap_or_else(|| "no readable discard counters".into());
        return Some(DiscardVerdict {
            item: "discard/fstrim activity".into(),
            state: "unmeasured".into(),
            reading: explanation,
            bar,
        });
    }
    Some(DiscardVerdict {
        item: "discard/fstrim activity".into(),
        state: "ok".into(),
        reading: "no sustained discard storm or long fstrim activating run".into(),
        bar,
    })
}

// ============================================================================
// 12. conflict (fleetd/bones/conflict.py)
// ============================================================================

#[derive(Clone, Debug)]
pub struct ConflictDelivery {
    pub lane: String,
    pub tip: String,
    pub trunk: Option<String>,
    pub recipient: String,
    pub files: Vec<String>,
    pub at: f64,
}

#[derive(Clone, Debug, Default)]
pub struct ConflictState {
    pub order: Vec<(String, String)>,
    pub deliveries: BTreeMap<(String, String), ConflictDelivery>,
    pub closed: BTreeMap<String, f64>,
    pub latest: BTreeMap<String, f64>,
    pub arrived: BTreeMap<String, f64>,
    pub arrived_ref: Option<String>,
}

pub fn apply_conflict_line(state: &mut ConflictState, line: &str, now: f64) -> bool {
    let Ok(row) = decode::<Value>(line.as_bytes()) else {
        return false;
    };
    let Some(obj) = row.as_object() else {
        return false;
    };
    let lane = obj
        .get("identity")
        .or_else(|| obj.get("lane"))
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let ts = obj.get("ts").and_then(Value::as_f64).unwrap_or(now);
    if let (Some(tip), Some(recipient)) = (
        obj.get("tip").and_then(Value::as_str).filter(|s| !s.is_empty()),
        obj.get("recipient")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
    ) {
        let key = (lane.clone(), tip.to_string());
        if !state.deliveries.contains_key(&key) {
            state.order.push(key.clone());
        }
        let files = obj
            .get("files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        state.deliveries.insert(
            key,
            ConflictDelivery {
                lane: lane.clone(),
                tip: tip.to_string(),
                trunk: obj.get("trunk").and_then(Value::as_str).map(str::to_owned),
                recipient: recipient.to_string(),
                files,
                at: ts,
            },
        );
        let entry = state.latest.entry(lane).or_insert(ts);
        if ts > *entry {
            *entry = ts;
        }
        return true;
    }
    if obj
        .get("closed")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && obj.get("tip").is_none()
    {
        let entry = state.closed.entry(lane).or_insert(0.0);
        if ts > *entry {
            *entry = ts;
        }
        return true;
    }
    false
}

pub fn conflict_obligation_id(lane: &str, tip: &str, recipient: &str) -> String {
    format!("resolve-conflict/{tip}@{recipient}/{lane}")
}

pub fn conflict_deliveries(state: &ConflictState) -> Vec<(String, &ConflictDelivery, String)> {
    let mut claimed = BTreeSet::new();
    let mut out = Vec::new();
    for key in &state.order {
        let Some(row) = state.deliveries.get(key) else {
            continue;
        };
        let short: String = row.tip.chars().take(12).collect();
        let legacy = format!("resolve-conflict/{short}@{}", row.recipient);
        let oid = if claimed.contains(&legacy) {
            conflict_obligation_id(&row.lane, &row.tip, &row.recipient)
        } else {
            legacy.clone()
        };
        claimed.insert(legacy);
        out.push((oid, row, row.lane.clone()));
    }
    out
}

pub fn conflict_settled(
    state: &ConflictState,
    lane: &str,
    tip: &str,
    delivered_at: f64,
    trunk: Option<&str>,
    lane_landed: Option<&str>,
) -> Option<String> {
    if state.closed.get(lane).is_some_and(|c| *c >= delivered_at) {
        return Some("the lane landed (its close row is in the latch)".into());
    }
    if let Some(proof) = lane_landed {
        return Some(proof.to_string());
    }
    if state
        .latest
        .get(lane)
        .is_some_and(|latest| *latest > delivered_at)
    {
        return Some("a newer tip of the lane was delivered to its author".into());
    }
    if let Some(t) = trunk {
        if state.arrived_ref.as_deref() == Some(t) && state.arrived.contains_key(tip) {
            return Some(format!("tip {} arrived on {}", &tip[..tip.floor_char_boundary(12)], t));
        }
    }
    None
}

pub fn open_conflict_deliveries<'a>(
    state: &'a ConflictState,
    trunk: Option<&str>,
    lane_landed: &BTreeMap<(String, String), String>,
) -> Vec<(String, &'a ConflictDelivery, String)> {
    let mut out: Vec<_> = conflict_deliveries(state)
        .into_iter()
        .filter(|(_, row, lane)| {
            conflict_settled(
                state,
                lane,
                &row.tip,
                row.at,
                trunk,
                lane_landed
                    .get(&(lane.clone(), row.tip.clone()))
                    .map(String::as_str),
            )
            .is_none()
        })
        .collect();
    out.sort_by(|a, b| a.1.at.total_cmp(&b.1.at).then_with(|| a.0.cmp(&b.0)));
    out
}

pub fn query_conflict(
    state: &ConflictState,
    args: &[String],
    trunk: Option<&str>,
    lane_landed: &BTreeMap<(String, String), String>,
) -> Vec<String> {
    let every = args.iter().any(|a| a == "--all");
    let mut items: Vec<&ConflictDelivery> = state.deliveries.values().collect();
    items.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut rows = Vec::new();
    for row in items {
        let why = conflict_settled(
            state,
            &row.lane,
            &row.tip,
            row.at,
            trunk,
            lane_landed
                .get(&(row.lane.clone(), row.tip.clone()))
                .map(String::as_str),
        );
        let short: String = row.tip.chars().take(12).collect();
        if why.is_none() && !every {
            rows.push(format!(
                "conflict {} tip {} -> {} at {:.1} (unanswered)",
                row.lane, short, row.recipient, row.at
            ));
        } else if every {
            rows.push(format!(
                "conflict {} tip {} -> {} at {:.1}: {}",
                row.lane,
                short,
                row.recipient,
                row.at,
                why.as_deref().unwrap_or("unanswered")
            ));
        }
    }
    if rows.is_empty() {
        vec!["no unanswered conflict delivery".into()]
    } else {
        rows
    }
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_conflict_settled_handles_multibyte_tip() {
        let mut st = ConflictState::default();
        let tip = format!("a{}", "é".repeat(7));
        st.arrived_ref = Some("main".into());
        st.arrived.insert(tip.clone(), 1_700_000_000.0);
        let got = conflict_settled(&st, "lane/demo", &tip, 1_700_000_000.0, Some("main"), None);
        assert!(got.is_some());
    }
}
