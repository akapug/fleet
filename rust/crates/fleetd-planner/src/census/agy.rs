use super::census::*;


/// `os.path.normpath` of a POSIX path.
pub(crate) fn normpath(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." && out.last().is_some_and(|l| *l != "..") {
            out.pop();
        } else if part != ".." || !abs {
            out.push(part);
        }
    }
    let body = out.join("/");
    match (abs, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

/// True when `path` names an agy conversation transcript (`agy_transcript_of`).
pub(crate) fn is_agy_transcript(path: &str) -> bool {
    agy_transcript_of(path).is_some()
}

/// The transcript of the conversation agy's own store file `<root>/conversations/<id>.{db,pb}` holds:
/// `<root>/brain/<id>/.system_generated/logs/transcript.jsonl`, whether or not it is there (a missing one reads UNKNOWN).
pub(super) fn agy_conversations_sibling(path: &str) -> Option<String> {
    let store = PathBuf::from(normpath(path));
    let id = store.file_name()?.to_str()?;
    let id = id.strip_suffix(".db").or_else(|| id.strip_suffix(".pb"))?;
    let folder = store.parent().filter(|d| d.file_name().is_some_and(|n| n == "conversations"))?;
    agy_transcript_of(&agy_transcript(&folder.parent()?.join("brain"), id).to_string_lossy())
}

/// Where a session's helpers are recorded.
pub(super) enum Layout {
    /// An agy conversation, by its transcript.
    Agy(String),
    /// The session directory a Claude-shaped harness keeps its `subagents/` tree in.
    Claude(PathBuf),
}

/// The layout the session `payload` names, or (reader, what, how) naming why this census cannot read its helpers. Every
/// count and every verdict asks it first: walked as a Claude session, a layout this census does not know has no
/// `subagents/` folder and counts a false 0.
pub(super) fn layout(payload: &Value) -> Result<Layout, (&'static str, &'static str, String)> {
    let tpath = payload.get("transcript_path").and_then(Value::as_str);
    if let Some(agy) = tpath.and_then(|p| agy_transcript_of(p).or_else(|| agy_conversations_sibling(p))) {
        return Ok(Layout::Agy(agy));
    }
    let Some(sess) = session_dir(payload) else {
        return Err(("parent-transcript", "the parent transcript", "not bound: the call names no transcript_path".into()));
    };
    match tpath.and_then(unread_harness) {
        Some(foreign) => Err(("harness", "the harness layout", foreign.into())),
        None => Ok(Layout::Claude(sess)),
    }
}

pub(crate) fn agy_conversation_id(path: &str) -> Option<String> {
    agy_transcript_of(path).map(|t| t.rsplit('/').nth(3).unwrap_or_default().to_owned())
}

pub(super) fn up(path: &str, n: usize) -> PathBuf {
    let mut p = PathBuf::from(normpath(path));
    for _ in 0..n {
        p.pop();
    }
    p
}

/// How deep the census follows agy conversations that spawn their own: a child's children, and theirs, to this depth.
pub(super) const AGY_NEST_MAX: usize = 4;

pub(super) fn agy_transcript(brain: &Path, cid: &str) -> PathBuf {
    brain.join(cid).join(".system_generated/logs/transcript.jsonl")
}

pub(super) fn sender_of(content: &str) -> Option<String> {
    content.match_indices("[Message]").find_map(|(at, m)| {
        let line = content[at + m.len()..].split('\n').next().unwrap_or_default();
        line.match_indices("sender=").find_map(|(i, s)| {
            let word = line[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
            let n = ident(&line[i + s.len()..]);
            (!word && n > 0).then(|| line[i + s.len()..i + s.len() + n].to_owned())
        })
    })
}

/// Bounded stat-keyed / incremental caches for Antigravity parent & spawn transcript reads.
pub(super) const AGY_CACHE_CAP: usize = 256;
pub(super) const AGY_PROOF_BYTES: usize = 64;
pub(super) const AGY_RACY_NS: i64 = 2_000_000_000;
/// read_agy_head_candidates' scan bounds: at most this many non-empty head segments are examined for sender=
/// records, and the head read itself stops at this many bytes — a bounded look at a transcript's head, whose
/// candidates past either bound belong to the message cache's deeper read, not this one.
pub(super) const AGY_HEAD_SEGMENTS: usize = 6;
pub(super) const AGY_HEAD_BYTES: u64 = 65536;

pub(super) fn stamp_settled(st: &fs::Metadata) -> bool {
    let mtime_ns = st.mtime().saturating_mul(1_000_000_000).saturating_add(st.mtime_nsec());
    let ctime_ns = st.ctime().saturating_mul(1_000_000_000).saturating_add(st.ctime_nsec());
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok());
    now_ns.is_some_and(|now| i128::from(now) - i128::from(mtime_ns.max(ctime_ns)) > i128::from(AGY_RACY_NS))
}

pub(super) struct AgyHeadEntry {
    pub(super) tick: u64,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) head_len: u64,
    pub(super) stamp: FileStamp,
    pub(super) proof: Vec<u8>,
    pub(super) complete: bool,
    pub(super) candidates: Vec<String>,
}

#[derive(Default)]
pub(super) struct AgyHeadCache {
    pub(super) tick: u64,
    pub(super) entries: HashMap<PathBuf, AgyHeadEntry>,
}

impl AgyHeadCache {
    pub(super) fn upsert(&mut self, path: PathBuf, mut entry: AgyHeadEntry) {
        if !self.entries.contains_key(&path) && self.entries.len() >= AGY_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(path, entry);
    }
}

#[derive(Default)]
pub(super) struct AgyMsgCache {
    pub(super) tick: u64,
    pub(super) entries: HashMap<PathBuf, (u64, FileStamp, Vec<String>)>,
}

impl AgyMsgCache {
    pub(super) fn upsert(&mut self, path: PathBuf, stamp: FileStamp, senders: Vec<String>) {
        if !self.entries.contains_key(&path) && self.entries.len() >= AGY_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(path, (tick, stamp, senders));
    }
}

pub(super) static AGY_HEAD_CACHE: OnceLock<Mutex<AgyHeadCache>> = OnceLock::new();
pub(super) static AGY_MSG_CACHE: OnceLock<Mutex<AgyMsgCache>> = OnceLock::new();

pub(super) fn agy_head_cache() -> &'static Mutex<AgyHeadCache> {
    AGY_HEAD_CACHE.get_or_init(|| Mutex::new(AgyHeadCache::default()))
}

pub(super) fn agy_msg_cache() -> &'static Mutex<AgyMsgCache> {
    AGY_MSG_CACHE.get_or_init(|| Mutex::new(AgyMsgCache::default()))
}

pub fn agy_has_child(parent: &str, cid: &str) -> bool {
    let Some(parent) = agy_transcript_of(parent) else {
        return false;
    };
    if cid.is_empty() {
        return false;
    }
    up(&parent, 3).join(".system_generated/subagents").join(format!("{cid}.json")).is_file()
        || agyledger::read(Path::new(&parent), None).is_ok_and(|l| l.ids.iter().any(|i| i == cid))
}

pub(super) fn read_head(path: &Path, max: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let (f, _) = open_regular(path).ok()?;
    f.take(max).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Read up to `max_lines` non-empty lines from the start of `path`, bounded by `max_bytes`, returning
/// `(candidates, bytes_read, first_64_proof, saw_all_lines)`.
pub(super) fn read_agy_head_candidates(path: &Path, cid: &str) -> (Vec<String>, u64, Vec<u8>, bool) {
    let Ok((f, _)) = open_regular(path) else {
        return (Vec::new(), 0, Vec::new(), false);
    };
    let mut rdr = BufReader::with_capacity(4096, f.take(AGY_HEAD_BYTES));
    let mut line_buf = Vec::new();
    let mut total_read = 0u64;
    let mut proof = Vec::with_capacity(AGY_PROOF_BYTES);
    let mut non_empty = 0usize;
    let mut candidates = Vec::new();
    while non_empty < AGY_HEAD_SEGMENTS {
        line_buf.clear();
        let Ok(n) = rdr.read_until(b'\n', &mut line_buf) else { break };
        if n == 0 {
            break;
        }
        if proof.len() < AGY_PROOF_BYTES {
            let take = (AGY_PROOF_BYTES - proof.len()).min(line_buf.len());
            proof.extend_from_slice(&line_buf[..take]);
        }
        total_read = total_read.saturating_add(n as u64);
        for seg in line_buf.split(|b| *b == b'\n' || *b == b'\r').filter(|l| !l.is_empty()) {
            non_empty += 1;
            if seg.windows(7).any(|w| w == b"sender=") {
                let rec: Option<Value> = serde_json::from_slice(seg).ok();
                if let Some(sender) = rec.as_ref().and_then(|r| r.get("content")?.as_str()).and_then(sender_of) {
                    if sender != cid && !candidates.contains(&sender) {
                        candidates.push(sender);
                    }
                }
            }
            if non_empty >= AGY_HEAD_SEGMENTS {
                break;
            }
        }
    }
    let complete = non_empty >= AGY_HEAD_SEGMENTS || total_read >= AGY_HEAD_BYTES;
    (candidates, total_read, proof, complete)
}

pub(super) fn agy_head_candidates_cached(path: &Path, cid: &str) -> Vec<String> {
    let Ok(st) = fs::symlink_metadata(path) else {
        if let Ok(mut c) = agy_head_cache().lock() {
            c.entries.remove(path);
        }
        return Vec::new();
    };
    if !st.file_type().is_file() {
        if let Ok(mut c) = agy_head_cache().lock() {
            c.entries.remove(path);
        }
        return Vec::new();
    }
    let stamp = file_stamp(&st);
    let settled = stamp_settled(&st);
    let held = agy_head_cache().lock().ok().and_then(|mut c| {
        let matched = c.entries.get(path).is_some_and(|e| e.dev == st.dev() && e.ino == st.ino());
        if !matched {
            return None;
        }
        c.tick = c.tick.wrapping_add(1);
        let tick = c.tick;
        let e = c.entries.get_mut(path)?;
        e.tick = tick;
        Some((e.head_len, e.stamp, e.proof.clone(), e.complete, e.candidates.clone()))
    });
    if let Some((head_len, cached_stamp, proof, complete, candidates)) = held {
        if cached_stamp == stamp && settled {
            return candidates;
        }
        if complete && st.len() > 4096 && st.len() >= head_len && !proof.is_empty() {
            if let Ok((mut f, _)) = open_regular(path) {
                let mut check = vec![0u8; proof.len()];
                if f.read_exact(&mut check).is_ok() && check == proof {
                    return candidates;
                }
            }
        }
    }
    let (candidates, head_len, proof, complete) = read_agy_head_candidates(path, cid);
    if let Ok(mut c) = agy_head_cache().lock() {
        c.upsert(
            path.to_path_buf(),
            AgyHeadEntry {
                tick: 0,
                dev: st.dev(),
                ino: st.ino(),
                head_len,
                stamp,
                proof,
                complete,
                candidates: candidates.clone(),
            },
        );
    }
    candidates
}

pub(super) fn agy_msg_senders_cached(msg_dir: &Path, cid: &str) -> Vec<String> {
    let Ok(dir_st) = fs::metadata(msg_dir) else {
        if let Ok(mut c) = agy_msg_cache().lock() {
            c.entries.remove(msg_dir);
        }
        return Vec::new();
    };
    let stamp = file_stamp(&dir_st);
    let settled = stamp_settled(&dir_st);
    if settled {
        if let Ok(mut c) = agy_msg_cache().lock() {
            if c.entries.get(msg_dir).is_some_and(|(_, s, _)| *s == stamp) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(msg_dir) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut candidates = Vec::new();
    let names = fs::read_dir(msg_dir).into_iter().flatten().flatten();
    let names = names.filter(|e| e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "read.json").take(8);
    for entry in names {
        let doc = read_head(&entry.path(), 65536).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let sender = doc.as_ref().and_then(|d| d.get("sender")?.as_str()).unwrap_or_default();
        if !sender.is_empty() && ident(sender) == sender.len() && sender != cid && !candidates.contains(&sender.to_owned()) {
            candidates.push(sender.to_owned());
        }
    }
    if settled {
        if let Ok(mut c) = agy_msg_cache().lock() {
            c.upsert(msg_dir.to_path_buf(), stamp, candidates.clone());
        }
    }
    candidates
}

/// Whether agy opened this conversation in a pane of its own: it then keeps `<agy home>/presence/<id>.lock`, which
/// no helper has. A helper conversation a person resumes gets one, and is a main conversation from then on.
pub(super) fn agy_opened(path: &str, cid: &str) -> bool {
    up(path, 5).join("presence").join(format!("{cid}.lock")).is_file()
}

pub(super) fn agy_direct_parent(path: &str) -> Option<String> {
    let cid = agy_conversation_id(path)?;
    if agy_opened(path, &cid) {
        return None;
    }
    let brain = up(path, 4);
    let norm = normpath(path);
    let mut candidates = agy_head_candidates_cached(Path::new(&norm), &cid);
    if candidates.is_empty() {
        candidates = agy_msg_senders_cached(&brain.join(&cid).join(".system_generated/messages"), &cid);
    }
    candidates.into_iter().map(|s| agy_transcript(&brain, &s).to_string_lossy().into_owned())
        .find(|p| Path::new(p).is_file() && agy_has_child(p, &cid))
}

/// The conversation that spawned the one a hook `payload` names, by agy's own records: `{"parent": id}` for a helper,
/// `{"parent": null}` for a conversation agy opened in a pane, or `{"unread": why}`.
pub(crate) fn caller_parent(payload: &Value) -> Value {
    let named = payload.get("transcript_path").and_then(Value::as_str).and_then(agy_transcript_of);
    let Some((own, cid)) = named.and_then(|own| agy_conversation_id(&own).map(|cid| (own, cid))) else {
        return json!({"unread": "the call names no agy transcript"});
    };
    if agy_opened(&own, &cid) {
        return json!({"parent": null});
    }
    match agy_direct_parent(&own).and_then(|p| agy_conversation_id(&p)) {
        Some(parent) => json!({"parent": parent}),
        None => json!({"unread": "no pane opened the conversation and no record names its parent"}),
    }
}

pub(crate) fn agy_parent_transcript(path: &str, hint: Option<&str>) -> Option<String> {
    let start = normpath(&agy_transcript_of(path)?);
    let (mut cur, mut seen) = (start.clone(), vec![start.clone()]);
    for _ in 0..4 {
        let Some(parent) = agy_direct_parent(&cur).map(|p| normpath(&p)) else { break };
        if seen.contains(&parent) {
            break;
        }
        seen.push(parent.clone());
        cur = parent;
    }
    if let Some(hint) = hint.filter(|_| cur == start).and_then(agy_transcript_of).map(|h| normpath(&h)) {
        if hint != cur && agy_conversation_id(&cur).is_some_and(|cid| agy_has_child(&hint, &cid)) {
            return agy_parent_transcript(&hint, None);
        }
    }
    Some(cur)
}

pub(super) fn agy_killed(parent_dir: &Path, cid: &str) -> bool {
    let doc = read_head(&parent_dir.join(".system_generated/subagents").join(format!("{cid}.json")), 16384);
    doc.and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|d| d["state"] == "SUBAGENT_STATE_KILLED")
}

/// Progressive tail probe sizes for [`agy_is_running`]: most AGY transcript records sit well inside 4 KiB,
/// so probing 4 KiB -> 16 KiB -> `k.tail_bytes` cuts cold/evicted reads up to 16x and shrinks `PLANNER_TAIL_CACHE`
/// entry size while returning the mathematically identical last complete JSON object.
pub(super) const AGY_TAIL_STEPS: [u64; 2] = [4 * 1024, 16 * 1024];

/// An agy child's (running, waiting) verdict.
pub(super) fn agy_is_running(path: &Path, k: &Knobs, deadline: Option<Instant>) -> Result<(bool, bool), Unread> {
    let mut steps = [0u64; 3];
    let mut n_steps = 0usize;
    for &s in &AGY_TAIL_STEPS {
        if s < k.tail_bytes {
            steps[n_steps] = s;
            n_steps += 1;
        }
    }
    steps[n_steps] = k.tail_bytes;
    n_steps += 1;

    let mut last: Option<Value> = None;
    for &step in &steps[..n_steps] {
        let lines = tail(path, step).ok_or_else(|| Unread("transcript.jsonl did not read".into()))?;
        last = lines
            .iter()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .find_map(|l| serde_json::from_str::<Value>(l).ok().filter(Value::is_object));
        if last.is_some() || step >= k.tail_bytes {
            break;
        }
        if fs::symlink_metadata(path).is_ok_and(|m| m.len() <= step) {
            break;
        }
    }
    let falsy = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::String(s) => s.is_empty(),
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::Bool(true) => false,
    };
    if !last.is_some_and(|r| r["type"] == "PLANNER_RESPONSE" && r["status"] == "DONE" && falsy(&r["tool_calls"])) {
        return Ok((true, false));
    }
    let waiting = !agyledger::read(path, deadline).map_err(Unread)?.open.is_empty();
    if !waiting {
        evict_planner_tail(path);
    }
    Ok((waiting, waiting))
}

pub fn agy_session(pid: i64, proc: &Path) -> Option<Map<String, Value>> {
    if pid <= 0 {
        return None;
    }
    let mut roots = BTreeSet::new();
    for entry in fs::read_dir(proc.join(pid.to_string()).join("fd")).ok()?.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else { continue };
        let target = target.to_string_lossy().into_owned();
        let Some((home, lock)) = target.rsplit_once("/presence/") else { continue };
        let Some(id) = lock.strip_suffix(".lock") else { continue };
        if home.is_empty() || !(8..=64).contains(&id.len()) || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
            continue;
        }
        let path = agy_transcript(&Path::new(home).join("brain"), id).to_string_lossy().into_owned();
        if Path::new(&path).is_file() {
            roots.insert(normpath(&agy_parent_transcript(&path, None).unwrap_or(path)));
        }
    }
    let [path] = Vec::from_iter(roots).try_into().ok()?;
    let mut got = Map::new();
    got.insert("session_id".into(), json!(agy_conversation_id(&path)));
    got.insert("transcript_path".into(), json!(path));
    Some(got)
}

impl Census {
    pub(super) fn agy_ledger(&mut self, parent: &Path, deadline: Option<Instant>) -> Result<agyledger::AgyLedger, Unread> {
        agyledger::read(parent, deadline).map_err(Unread)
    }

    pub(super) fn agy_killed_cached(&mut self, parent_dir: &Path, cid: &str) -> bool {
        let desc = parent_dir.join(".system_generated/subagents").join(format!("{cid}.json"));
        let Ok(st) = fs::symlink_metadata(&desc) else {
            self.agy_killed.remove(&desc);
            return false;
        };
        if !st.file_type().is_file() {
            self.agy_killed.remove(&desc);
            return false;
        }
        let stamp = file_stamp(&st);
        let settled = stamp_settled(&st);
        if settled {
            if let Some((cached, killed)) = self.agy_killed.get(&desc) {
                if *cached == stamp {
                    return *killed;
                }
            }
        }
        let killed = agy_killed(parent_dir, cid);
        if settled {
            keep(&mut self.agy_killed, desc, (stamp, killed));
        }
        killed
    }

    pub(super) fn agy_is_running_cached(&mut self, child: &Path, k: &Knobs, deadline: Option<Instant>) -> Result<(bool, bool), Unread> {
        let Ok(st) = fs::symlink_metadata(child) else {
            self.agy_tails.remove(child);
            return agy_is_running(child, k, deadline);
        };
        if !st.file_type().is_file() {
            self.agy_tails.remove(child);
            return agy_is_running(child, k, deadline);
        }
        let stamp = file_stamp(&st);
        let settled = stamp_settled(&st);
        if settled {
            if let Some((cached, tail_b, running)) = self.agy_tails.get(child) {
                if *cached == stamp && *tail_b == k.tail_bytes {
                    return Ok(*running);
                }
            }
        }
        let running = agy_is_running(child, k, deadline)?;
        if settled {
            keep(&mut self.agy_tails, child.to_path_buf(), (stamp, k.tail_bytes, running));
        }
        Ok(running)
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn agy_walk(&mut self, tpath: &str, enough: Option<u64>, now: f64, k: &Knobs, deadline: Instant)
                -> Result<Vec<(String, PathBuf, Option<(bool, bool)>)>, (&'static str, &'static str, String)> {
        let walk = |how: String| ("census-walk", "the agy subagent transcript walk", how);
        let parent = agy_parent_transcript(tpath, None).unwrap_or_else(|| tpath.to_owned());
        // A conversation whose transcript is not there says nothing of its helpers: UNKNOWN, never none.
        if fs::symlink_metadata(&parent).is_err() {
            return Err(("agy-transcript", "the agy conversation transcript", format!("{parent} is not there")));
        }
        let brain = up(&parent, 4);
        // A live PID can release this conversation, and an unheld lock can be acquired before the next count.
        // Share proof across the tree, never across walks; no lock-table read for an empty tree.
        let started = std::cell::LazyCell::new(|| fleetd_tasks::lane_census::agy_process(&parent).map(|(_, at, _)| at));
        let (mut out, mut working, mut seen) = (Vec::new(), 0u64, BTreeSet::new());
        let mut parents = vec![(parent.clone(), 0usize)];
        while let Some((parent, depth)) = parents.pop() {
            let parent_dir = up(&parent, 3);
            let ledger = self.agy_ledger(Path::new(&parent), Some(deadline)).map_err(|Unread(how)| walk(how))?;
            for cid in ledger.ids {
                if Instant::now() >= deadline {
                    return Err(walk("budget".into()));
                }
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let child = agy_transcript(&brain, &cid);
                let st = match fs::metadata(&child) {
                    Ok(st) => st,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(walk(child.to_string_lossy().into_owned())),
                };
                if now - mtime(&st) >= k.live_max_age_s {
                    continue;
                }
                if depth < AGY_NEST_MAX && brain.join(&cid).join(".system_generated/subagents").is_dir() {
                    parents.push((child.to_string_lossy().into_owned(), depth + 1));
                }
                let refused = ledger.refused.iter().any(|(id, at)| *id == cid
                    && fleetd_infra::time::UtcTimestamp::parse_rfc3339(at).is_some_and(|ts| {
                        let m = mtime(&st);
                        if at.contains('.') { m <= ts.as_unix_f64() } else { m.floor() <= ts.as_unix_f64() }
                    }));
                let verdict = if refused || self.agy_killed_cached(&parent_dir, &cid) || started.is_some_and(|at| mtime(&st) < at) {
                    Some((false, false))
                } else {
                    match self.agy_is_running_cached(&child, k, Some(deadline)) {
                        Ok(verdict) => Some(verdict),
                        Err(Unread(how)) if how == "budget" => return Err(walk(how)),
                        Err(_) => None,
                    }
                };
                working += u64::from(verdict == Some((true, false)));
                out.push((cid, child, verdict));
                if verdict.is_some_and(|v| v.0) && enough.is_some_and(|e| working >= e) {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    pub(super) fn agy_count(&mut self, tpath: &str, enough: Option<u64>, now: f64, k: &Knobs, why: &mut Map<String, Value>,
                 parts: &mut Map<String, Value>) -> Option<u64> {
        let start = Instant::now();
        let walked = self.agy_walk(tpath, enough, now, k, budget_deadline(start, k.count_budget_s)).and_then(|rows| {
            let verdicts: Option<Vec<(bool, bool)>> = rows.into_iter().map(|(_, _, verdict)| verdict).collect();
            verdicts.ok_or_else(|| ("child-tail", "an agy child transcript tail", "transcript.jsonl did not read".to_owned()))
        });
        let verdicts = match walked {
            Ok(verdicts) => verdicts,
            Err((reader, what, how)) => {
                set(why, reader, what, &how);
                why.insert("ms".into(), json!(start.elapsed().as_millis() as u64));
                return None;
            }
        };
        let count = verdicts.iter().filter(|v| v.0).count() as u64;
        let waiting = verdicts.iter().filter(|v| v.0 && v.1).count() as u64;
        parts.extend([("working".into(), json!(count - waiting)), ("waiting".into(), json!(waiting))]);
        if enough.is_some_and(|e| count > 0 && count - waiting >= e) {
            parts.insert("partial".into(), json!(true));
        }
        Some(count)
    }
}
