use super::census::*;

pub(super) fn set(why: &mut Map<String, Value>, reader: &str, what: &str, how: &str) {
    why.insert("reader".into(), json!(reader));
    why.insert("what".into(), json!(what));
    why.insert("how".into(), json!(how));
}

/// The spawn door's unexpired lane reservations: read and pruned under the record's one lock
/// (`fleetd_infra::spawnreserve::takes`), so a count never reads a take a launch is writing. `Err` when it does not read.
pub(super) fn reserve_takes(state_root: &std::path::Path, ttl: f64, now: f64) -> Result<Vec<fleetd_infra::spawnreserve::Take>, String> {
    fleetd_infra::spawnreserve::takes(state_root, ttl, now)
}

/// Python's `%g` of a budget in seconds.
pub(super) fn py_g(x: f64) -> String {
    let s = format!("{x}");
    s.strip_suffix(".0").map_or(s.clone(), str::to_owned)
}

/// Why a reader phase did not read, in the same words the census's own `why.how` uses: the budget's own line (naming the
/// setting), or the folder/name that did not list. `walked` is the count the reader carries (None where the phase stopped
/// before it could say, so no count is invented).
pub(super) fn unread_words(what: String, start: Instant, walked: Option<u64>, k: &Knobs) -> String {
    if what == "budget" {
        let ms = start.elapsed().as_millis();
        let key = if OWN_BUDGET_S.get().is_some() { "hourly count budget" } else { "subagent_cap.count_budget_s" };
        return match walked {
            Some(n) => format!(
                "passed {key} ({} s) after {ms} ms, {n} transcripts in",
                py_g(k.count_budget_s)
            ),
            None => format!("passed {key} ({} s) after {ms} ms", py_g(k.count_budget_s)),
        };
    }
    format!("{what} did not list")
}

/// A shell half that did not read: `shells_why` naming it, never an empty `shells` list read as zero shells.
pub(super) fn unread_half(why: String) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("shells_why".into(), json!(why));
    out
}

pub(super) fn with_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

pub fn session_dir(payload: &Value) -> Option<PathBuf> {
    let path = payload.get("transcript_path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let here = Path::new(path).parent().unwrap_or(Path::new(""));
    if here.file_name().is_some_and(|n| n == "subagents") {
        return here.parent().map(Path::to_path_buf);
    }
    if let Some(sid) = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "." && *s != ".." && !s.contains(['/', '\\', '\0']))
    {
        return Some(here.join(sid));
    }
    let plain = fleetd_infra::transcript::plain_name(Path::new(path));
    plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)
}

pub(super) fn unread_harness(path: &str) -> Option<&'static str> {
    // Cursor and Grok: `agent-transcripts/<id>/<id>.jsonl`, its helpers in `agent-transcripts/<id>/subagents/`.
    if path.split('/').any(|part| part == "agent-transcripts") {
        return Some("a Cursor or Grok session keeps its children outside the subagents tree this census reads");
    }
    let mut head = [0u8; 256];
    // No-follow and non-blocking, regular files only: a FIFO here would hang the census, a link would read elsewhere.
    let n = open_regular(Path::new(path)).and_then(|(mut f, _)| f.read(&mut head)).ok()?;
    let head = String::from_utf8_lossy(&head[..n]);
    let first = head.split('\n').next().unwrap_or_default();
    let codex = first.starts_with('{')
        && first.find("\"type\":").is_some_and(|at| at <= 201 && first[at + 7..].trim_start().starts_with("\"session_meta\""));
    codex.then_some("a native Codex rollout keeps its children outside the subagents tree this census reads")
}

/// Open a regular file without following a symlink or blocking on a FIFO.
pub(super) fn open_regular(path: &Path) -> std::io::Result<(fs::File, fs::Metadata)> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let f = fleetd_infra::transcript::open_own(path)?;
        let st = f.metadata()?;
        return Ok((f, st));
    }
    let f = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true)?;
    let st = f.metadata()?;
    st.file_type().is_file().then_some((f, st)).ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

pub(super) const PLANNER_TAIL_CAP: usize = 1024;
pub(super) const PLANNER_TAIL_MAX_BYTES: usize = 16 << 20;
pub(super) const PLANNER_TAIL_MAX_ENTRY: usize = 1 << 20;
pub(super) const PLANNER_TAIL_PROBE: usize = 64;

pub(super) struct PlannerTailEntry {
    pub(super) stamp: FileStamp,
    pub(super) window_start: u64,
    pub(super) tail_probe: Vec<u8>,
    pub(super) bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct PlannerTailCache {
    pub(super) total_bytes: usize,
    pub(super) entries: Vec<(PathBuf, PlannerTailEntry)>,
}

impl PlannerTailCache {
    pub(super) fn evict(&mut self, path: &Path) {
        if let Some(pos) = self.entries.iter().position(|(p, _)| p == path) {
            let (_, old) = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.capacity());
        }
    }

    pub(super) fn put(&mut self, path: PathBuf, entry: PlannerTailEntry) {
        self.evict(&path);
        let cap = entry.bytes.capacity();
        if cap > PLANNER_TAIL_MAX_ENTRY {
            return;
        }
        while self.entries.len() >= PLANNER_TAIL_CAP || self.total_bytes.saturating_add(cap) > PLANNER_TAIL_MAX_BYTES {
            if self.entries.is_empty() {
                break;
            }
            let (_, old) = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.capacity());
        }
        self.total_bytes = self.total_bytes.saturating_add(cap);
        self.entries.push((path, entry));
    }
}

pub(super) static PLANNER_TAIL_CACHE: OnceLock<Mutex<PlannerTailCache>> = OnceLock::new();

pub(super) fn planner_tail_cache() -> &'static Mutex<PlannerTailCache> {
    PLANNER_TAIL_CACHE.get_or_init(Default::default)
}

pub(super) fn evict_planner_tail(path: &Path) {
    if let Some(c) = PLANNER_TAIL_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).evict(path);
    }
}

/// Compact process-wide LRU of settled finished subagent `tail_walk` verdicts (`!walk.running`), keyed by
/// `(path, FileStamp, tail_bytes, interrupt_marker)`. Replaces 64 KiB raw tail buffers in `PLANNER_TAIL_CACHE`
/// (~150 B/entry vs 64 KiB) so finished subagents neither evict live subagents from `PLANNER_TAIL_CACHE`
/// nor force fresh `Census::default()` callers to re-read dead transcripts cold.
pub(super) struct SettledWalkEntry {
    pub(super) stamp: FileStamp,
    pub(super) tail_bytes: u64,
    pub(super) interrupt_marker: String,
    pub(super) waiting: bool,
    pub(super) tick: u64,
}

#[derive(Default)]
pub(super) struct SettledWalkCache {
    pub(super) tick: u64,
    pub(super) entries: HashMap<PathBuf, SettledWalkEntry>,
}

pub(super) static PLANNER_SETTLED_WALK: OnceLock<Mutex<SettledWalkCache>> = OnceLock::new();

pub(super) fn planner_settled_walk() -> &'static Mutex<SettledWalkCache> {
    PLANNER_SETTLED_WALK.get_or_init(Default::default)
}

pub(super) fn lookup_settled_walk(path: &Path, stamp: FileStamp, tail_bytes: u64, interrupt_marker: &str) -> Option<bool> {
    let mut guard = planner_settled_walk().lock().unwrap_or_else(|e| e.into_inner());
    let matched = guard
        .entries
        .get(path)
        .filter(|e| e.stamp == stamp && e.tail_bytes == tail_bytes && e.interrupt_marker == interrupt_marker)
        .map(|e| e.waiting);
    if let Some(waiting) = matched {
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        if let Some(e) = guard.entries.get_mut(path) {
            e.tick = tick;
        }
        return Some(waiting);
    }
    None
}

pub(super) fn record_settled_walk(path: &Path, stamp: FileStamp, tail_bytes: u64, interrupt_marker: &str, waiting: bool) {
    let mut guard = planner_settled_walk().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.entries.contains_key(path) && guard.entries.len() >= MEMO_MAX {
        if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(p, _)| p.clone()) {
            guard.entries.remove(&oldest);
        }
    }
    guard.tick = guard.tick.wrapping_add(1);
    let tick = guard.tick;
    guard.entries.insert(
        path.to_path_buf(),
        SettledWalkEntry {
            stamp,
            tail_bytes,
            interrupt_marker: interrupt_marker.to_owned(),
            waiting,
            tick,
        },
    );
}

pub(super) fn lines_from_tail_slice(slice: &[u8], cut_first: bool) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(slice).split('\n').map(str::to_owned).collect();
    if cut_first && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

pub(super) fn tail(path: &Path, size: u64) -> Option<Vec<String>> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let (bytes, cut) = fleetd_infra::transcript::tail(path, size).ok()?;
        return Some(lines_from_tail_slice(&bytes, cut));
    }
    let st = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            evict_planner_tail(path);
            return None;
        }
    };
    let stamp = file_stamp(&st);
    let end = st.len();
    let want = usize::try_from(end.min(size)).ok()?;
    let append_candidate = {
        let mut guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.entries.iter().position(|(p, _)| p == path) {
            if guard.entries[pos].1.stamp == stamp && guard.entries[pos].1.bytes.len() >= want {
                let start = guard.entries[pos].1.bytes.len() - want;
                let lines = lines_from_tail_slice(&guard.entries[pos].1.bytes[start..], end > size);
                fleetd_infra::filecache::touch(&mut guard.entries, pos);
                return Some(lines);
            }
            let e = &guard.entries[pos].1;
            let same_inode = e.stamp.dev == stamp.dev && e.stamp.ino == stamp.ino;
            let grew = end > e.stamp.len;
            let delta = end.saturating_sub(e.stamp.len);
            let new_window_start = end.saturating_sub(size);
            if same_inode && grew && delta < size && e.window_start <= new_window_start {
                let (_, entry) = guard.entries.remove(pos);
                guard.total_bytes = guard.total_bytes.saturating_sub(entry.bytes.capacity());
                Some(entry)
            } else {
                let (_, old) = guard.entries.remove(pos);
                guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes.capacity());
                None
            }
        } else {
            None
        }
    };

    let (mut f, fmeta) = match open_regular(path) {
        Ok(v) => v,
        Err(_) => {
            evict_planner_tail(path);
            return None;
        }
    };
    let fend = fmeta.len();
    let fstamp = file_stamp(&fmeta);

    if let Some(mut entry) = append_candidate {
        let probe_len = entry.tail_probe.len();
        let prev_len = entry.stamp.len;
        if fstamp.dev == entry.stamp.dev && fstamp.ino == entry.stamp.ino && fend >= prev_len {
            let delta = fend - prev_len;
            let new_window_start = fend.saturating_sub(size);
            if delta < size && entry.window_start <= new_window_start {
                if let Some(read_start) = prev_len.checked_sub(probe_len as u64) {
                    let total_read = fend - read_start;
                    if let Ok(need) = usize::try_from(total_read) {
                        let mut patch = vec![0u8; need];
                        if f.seek(SeekFrom::Start(read_start)).is_ok()
                            && f.read_exact(&mut patch).is_ok()
                            && &patch[..probe_len] == entry.tail_probe.as_slice()
                        {
                            let appended = &patch[probe_len..];
                            let keep_cap = (entry.bytes.len() as u64)
                                .max(size)
                                .min(PLANNER_TAIL_MAX_ENTRY as u64) as usize;
                            let combined = entry.bytes.len().saturating_add(appended.len());
                            let drop_front = combined.saturating_sub(keep_cap);
                            if drop_front > 0 {
                                let kept = entry.bytes.len().saturating_sub(drop_front);
                                if kept > 0 {
                                    entry.bytes.copy_within(drop_front.., 0);
                                }
                                entry.bytes.truncate(kept);
                            }
                            entry.bytes.extend_from_slice(appended);
                            if entry.bytes.capacity() > entry.bytes.len().saturating_add(4096) {
                                entry.bytes.shrink_to_fit();
                            }
                            let want_now = usize::try_from(fend.min(size)).ok()?;
                            let slice_start = entry.bytes.len().saturating_sub(want_now);
                            let lines = lines_from_tail_slice(&entry.bytes[slice_start..], fend > size);
                            let keep_probe = PLANNER_TAIL_PROBE.min(entry.bytes.len());
                            entry.tail_probe = entry.bytes[entry.bytes.len() - keep_probe..].to_vec();
                            entry.window_start = fend.saturating_sub(entry.bytes.len() as u64);
                            entry.stamp = fstamp;
                            if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == fstamp) {
                                planner_tail_cache()
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .put(path.to_path_buf(), entry);
                            }
                            return Some(lines);
                        }
                    }
                }
            }
        }
    }

    // The plain tail window is shared process-wide (`transcript::tail_window`): the lane census's facts or any
    // `transcript::tail` reader may already hold these bytes under a current stamp, so a cold pass reads each file once.
    let (mut buf, fend, fstamp, start) = match fleetd_infra::transcript::tail_window(path, size).ok().flatten() {
        Some((bytes, stamp)) => {
            let fend = stamp.len;
            let start = fend.saturating_sub(bytes.len() as u64);
            (bytes, fend, stamp, start)
        }
        None => {
            let start = fend.saturating_sub(size);
            f.seek(SeekFrom::Start(start)).ok()?;
            let want_now = usize::try_from(fend - start).ok()?;
            let mut buf = Vec::with_capacity(want_now);
            f.read_to_end(&mut buf).ok()?;
            (buf, fend, fstamp, start)
        }
    };
    let lines = lines_from_tail_slice(&buf, fend > size);
    if buf.len() <= PLANNER_TAIL_MAX_ENTRY
        && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == fstamp)
    {
        if buf.capacity() > buf.len() {
            buf.shrink_to_fit();
        }
        let keep_probe = PLANNER_TAIL_PROBE.min(buf.len());
        let tail_probe = buf[buf.len() - keep_probe..].to_vec();
        planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
            path.to_path_buf(),
            PlannerTailEntry {
                stamp: fstamp,
                window_start: start,
                tail_probe,
                bytes: buf,
            },
        );
    }
    Some(lines)
}
