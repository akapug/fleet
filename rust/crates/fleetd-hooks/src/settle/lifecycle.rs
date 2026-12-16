//! Lifecycle settlement writers matching gen3's on-disk schemas:
//! - `SubagentStop`: `deleg/.deleg_stopped.<sha256(sid)>.<sha256(agent)>` & `saecho/.echoed.<sha256(agent)>`

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use fleetd_chat::post::{dm as chat_dm, PostOptions};
use fleetd_chat::store::ChatStore;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Value};

const SEEN_KEEP: usize = 256;
const MAX_TRANSCRIPT_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const SAECHO_SENDER: &str = "sa-echo";
const STALE_BACKLOG_AGE_S: f64 = 3600.0;
const DEFAULT_DIGEST_OVER: usize = 3;
const DEFAULT_DIGEST_LINE_CHARS: usize = 160;
const DEFAULT_MAX_POSTS_PER_PASS: usize = 32;
const TRAILERS: &[&str] = &["This is how Claude Code surfaces messages", "Address this before completing your current task."];

fn safe_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\\') && !s.contains('\0')
}

pub(crate) fn subagent_tombstone(chat_dir: &Path, session: &str, agent: &str) -> Result<(), String> {
    if session.is_empty() || agent.trim().is_empty() { return Err("subagent_tombstone requires session and agent".into()); }
    let dir = chat_dir.join("state/deleg");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let name = format!(".deleg_stopped.{}.{}", sha256_hex(session.as_bytes()), sha256_hex(agent.as_bytes()));
    let body = pyjson::dumps_spaced(&PyJson::from(&json!({ "agent": agent, "session": session })));
    replace_atomic(&dir.join(name), body.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| format!("tombstone: {e}"))
}

fn transcript_candidates(agent: &str, session: &str, tpath: Option<&str>, atpath: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push = |v: &mut Vec<PathBuf>, p: PathBuf| if !v.contains(&p) { v.push(p); };
    if let Some(d) = atpath.map(str::trim).filter(|s| !s.is_empty()) { push(&mut out, PathBuf::from(d)); }
    if !safe_component(agent) { return out; }
    let leaf = format!("agent-{agent}.jsonl");
    let Some(tp) = tpath.filter(|s| !s.is_empty()) else { return out; };
    let (tp_path, base) = (Path::new(tp), Path::new(tp).parent().unwrap_or(Path::new("")));
    let bname = tp_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if bname == leaf { push(&mut out, tp_path.to_path_buf()); }
    let (mut roots, mut hop) = (Vec::new(), base.to_path_buf());
    for _ in 0..4 {
        if hop.file_name().and_then(|n| n.to_str()) == Some("subagents") { roots.push(hop); break; }
        match hop.parent() { Some(p) if p != hop && !p.as_os_str().is_empty() => hop = p.to_path_buf(), _ => break }
    }
    if roots.is_empty() {
        let stem = bname.rfind(".jsonl").map_or("", |i| &bname[..i]);
        for d in [session, stem] { if safe_component(d) { push(&mut roots, base.join(d).join("subagents")); } }
    }
    for root in roots {
        push(&mut out, root.join(&leaf));
        if let Ok(entries) = fs::read_dir(root.join("workflows")) {
            let mut found: Vec<PathBuf> = entries.flatten().map(|e| e.path().join(&leaf)).filter(|p| p.is_file()).collect();
            found.sort();
            for p in found { push(&mut out, p); }
        }
    }
    out
}

struct OwnerEntry {
    text: String,
    typed_at: Option<String>,
}

fn owner_entry(row: &Value) -> Option<OwnerEntry> {
    if row.get("type").and_then(Value::as_str) != Some("user") { return None; }
    let msg = row.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("user") { return None; }
    let text = match msg.get("content")? {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Array(a) => {
            let s = a.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
            if s.is_empty() { return None; } else { s }
        }
        _ => return None,
    };
    let labelled = text.strip_prefix("The ").and_then(|rest| {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        if !first.is_ascii_alphabetic() { return None; }
        let mut end = first.len_utf8();
        loop {
            if let Some(after) = rest[end..].strip_prefix(" sent a") {
                for cand in [" new message", " message"] {
                    if after.strip_prefix(cand).is_some_and(|t| t.starts_with('.') || t.starts_with(':') || t.starts_with(" while")) {
                        return Some(rest[..end].trim().to_ascii_lowercase());
                    }
                }
            }
            match chars.next() {
                Some((i, c)) if c.is_alphanumeric() || matches!(c, '_' | ' ' | '-') => end = i + c.len_utf8(),
                _ => return None,
            }
        }
    });
    match row.get("origin").and_then(|o| o.get("kind")) {
        Some(v) if !v.is_null() => if v.as_str() != Some("human") { return None; },
        _ => if !row.get("isMeta").is_some_and(super::truthy) || labelled.as_deref() != Some("user") { return None; },
    }
    let mut body = if labelled.is_some() { text.find('\n').map_or("", |nl| &text[nl + 1..]) } else { text.as_str() };
    for tr in TRAILERS {
        if let Some(cut) = body.find(&format!("\n\n{tr}")) { body = &body[..cut]; } else if body.starts_with(tr) { body = ""; }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let typed_at = ["timestamp", "ts", "created_at"]
        .iter()
        .find_map(|k| row.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_owned);
    Some(OwnerEntry { text: trimmed.to_string(), typed_at })
}

/// The transcript the echo sweep reads for `agent`: the first candidate that is a file. `saecho.pending` asks the same
/// question, so a transcript the sweep would read never reads as nothing pending.
pub(crate) fn echo_transcript(agent: &str, session: &str, tpath: Option<&str>, atpath: Option<&str>) -> Option<PathBuf> {
    transcript_candidates(agent.trim(), session, tpath, atpath).into_iter().find(|p| p.is_file())
}

/// Open an approved transcript: an alias resolves to its target once, the target opens without following a link and
/// without blocking (a substituted FIFO never hangs the reader), and only a regular file reads.
fn open_transcript(path: &Path) -> Option<(fs::File, fs::Metadata)> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // fail-open-allow: a transcript that does not open is nothing to echo; the sweep keeps its cursor and pending reads zero
    let f = open_no_follow(&real, OpenOptions::new().read(true), true).ok()?;
    let meta = f.metadata().ok().filter(fs::Metadata::is_file)?;
    Some((f, meta))
}

/// Where a read of `meta` starts from the cursor `(offset, inode)`: the cursor, unless the file was replaced or shrank.
fn scan_start(meta: &fs::Metadata, prior: (u64, u64)) -> (u64, u64) {
    if meta.ino() != prior.1 || meta.len() < prior.0 { (0, meta.ino()) } else { prior }
}

/// The sweep's state file for `agent` in `chat_dir`, and the per-session name it replaced.
fn echo_state_paths(chat_dir: &Path, agent: &str, session: &str) -> (PathBuf, PathBuf) {
    let (dir, ah) = (chat_dir.join("state/saecho"), sha256_hex(agent.as_bytes()));
    (dir.join(format!(".echoed.{ah}")), dir.join(format!(".echoed.{}.{ah}", sha256_hex(session.as_bytes()))))
}

/// The sweep's saved state for `agent`, `{}` when none reads or it names another agent.
fn echo_state(spath: &Path, legacy: &Path, agent: &str) -> Value {
    let rd = |p: &Path| match read_regular(p) { Ok(b) => serde_json::from_slice::<Value>(&b).ok(), Err(_) => None };
    rd(spath).or_else(|| rd(legacy)).filter(|s| s.get("agent").and_then(Value::as_str) == Some(agent)).unwrap_or_else(|| json!({}))
}

fn echo_offset(st: &Value) -> (u64, u64) {
    st.get("offset").and_then(Value::as_array).filter(|a| a.len() == 2).and_then(|a| Some((a[0].as_u64()?, a[1].as_u64()?))).unwrap_or((0, 0))
}

/// The cursor the sweep keeps for `agent` in `chat_dir`: `(offset, inode)` where its last read stopped, `(0, 0)` for none.
pub(crate) fn echo_cursor(chat_dir: &Path, agent: &str, session: &str) -> (u64, u64) {
    let agent = agent.trim();
    let (spath, legacy) = echo_state_paths(chat_dir, agent, session);
    echo_offset(&echo_state(&spath, &legacy, agent))
}

/// Pending counts and the sweep parses the same complete rows. Bound the reader before buffering, keep only one row,
/// and leave a partial tail (including one cut by the byte limit) for the next sweep. Discard results on read error.
pub(crate) fn scan_transcript_lines(path: &Path, prior: (u64, u64), mut visit: impl FnMut(&[u8])) -> Option<(u64, u64)> {
    let (mut f, meta) = open_transcript(path)?;
    let mut off = scan_start(&meta, prior);
    if off.0 == meta.len() { return Some(off); }
    f.seek(SeekFrom::Start(off.0)).ok()?;
    let mut reader = BufReader::new(f.take(MAX_TRANSCRIPT_SCAN_BYTES));
    let mut row = Vec::new();
    loop {
        row.clear();
        let n = reader.read_until(b'\n', &mut row).ok()?;
        let Some(line) = row.strip_suffix(b"\n") else { return Some(off) };
        visit(line);
        off.0 += n as u64;
    }
}

fn scan_transcript(path: &Path, prior: (u64, u64)) -> (Vec<OwnerEntry>, (u64, u64), bool) {
    let mut entries = Vec::new();
    let cursor = scan_transcript_lines(path, prior, |line| {
        if let Some(entry) = serde_json::from_slice::<Value>(line).ok().and_then(|r| owner_entry(&r)) {
            entries.push(entry);
        }
    });
    match cursor {
        Some(off) => (entries, off, true),
        None => (Vec::new(), prior, false),
    }
}

fn setting_usize(settings: Option<&BTreeMap<String, Value>>, key: &str, default: usize, min: usize, max: usize) -> usize {
    settings
        .and_then(|s| s.get(key))
        .and_then(Value::as_i64)
        .and_then(|n| usize::try_from(n).ok())
        .map_or(default, |n| n.clamp(min, max))
}

fn opening_line(text: &str, max_chars: usize) -> String {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut chars = first.chars();
    let clipped: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{clipped}...") } else { clipped }
}

fn typed_label(typed_at: Option<&str>) -> String {
    match typed_at {
        Some(ts) => format!("typed {ts}"),
        None => "typed time unknown".to_string(),
    }
}

fn stale_span(batch: &[(OwnerEntry, String, String)], now_s: Option<f64>) -> Option<(String, String)> {
    let now_s = now_s?;
    let mut oldest: Option<(f64, &str)> = None;
    let mut newest: Option<(f64, &str)> = None;
    for (entry, _, _) in batch {
        let Some(raw) = entry.typed_at.as_deref() else { continue };
        let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(raw).map(fleetd_infra::time::UtcTimestamp::as_unix_f64) else {
            continue;
        };
        if oldest.is_none_or(|(o, _)| ep < o) {
            oldest = Some((ep, raw));
        }
        if newest.is_none_or(|(n, _)| ep > n) {
            newest = Some((ep, raw));
        }
    }
    let (old_ep, old_raw) = oldest?;
    if now_s - old_ep > STALE_BACKLOG_AGE_S {
        Some((old_raw.to_string(), newest.map_or(old_raw, |(_, n)| n).to_string()))
    } else {
        None
    }
}

fn digest_body(
    agent: &str,
    transcript: &Path,
    batch: &[(OwnerEntry, String, String)],
    max_chars: usize,
    stale: Option<&(String, String)>,
) -> String {
    let mut out = match stale {
        Some((first_ts, last_ts)) => format!(
            "[sa-echo] held back, typed between {first_ts} and {last_ts}, the helper already saw these (subagent {agent}, {} message(s), transcript: {}):",
            batch.len(),
            transcript.display()
        ),
        None => format!(
            "[sa-echo] subagent {agent} received {} direct owner messages (transcript: {}):",
            batch.len(),
            transcript.display()
        ),
    };
    for (i, (entry, _, _)) in batch.iter().enumerate() {
        out.push_str(&format!("\n{}. [{}] {}", i + 1, typed_label(entry.typed_at.as_deref()), opening_line(&entry.text, max_chars)));
    }
    out
}

#[cfg(test)]
pub(crate) fn saecho_sweep(chat_dir: &Path, agent_id: &str, session: &str, tpath: Option<&str>, atpath: Option<&str>, seat: &str) -> Result<(), String> {
    saecho_sweep_with_store(chat_dir, agent_id, session, tpath, atpath, seat, None, None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn saecho_sweep_with_store(
    chat_dir: &Path,
    agent_id: &str,
    session: &str,
    tpath: Option<&str>,
    atpath: Option<&str>,
    seat: &str,
    store: Option<&ChatStore>,
    settings: Option<&BTreeMap<String, Value>>,
) -> Result<(), String> {
    let agent = agent_id.trim();
    if agent.is_empty() || seat.is_empty() { return Ok(()); }
    let Some(path) = echo_transcript(agent, session, tpath, atpath) else { return Ok(()); };
    let dir = chat_dir.join("state/saecho");
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let (spath, legacy) = echo_state_paths(chat_dir, agent, session);
    let Ok(_lock) = LockGuard::try_exclusive(&PathBuf::from(format!("{}.lock", spath.display()))) else { return Ok(()); };
    let st = echo_state(&spath, &legacy, agent);
    let prior = echo_offset(&st);
    let arr = |k: &str| st.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let v2 = st.get("v").and_then(Value::as_i64) == Some(2);
    let mut seen = if v2 { arr("seen") } else { Vec::new() };
    let mut seen_text = if st.get("session").and_then(Value::as_str) != Some(session) { Vec::new() } else if v2 { arr("seen_text") } else { arr("seen") };
    let (entries, new_off, ok) = scan_transcript(&path, prior);

    let mut fresh: Vec<(OwnerEntry, String, String)> = Vec::new();
    for entry in entries {
        let s_key = sha256_hex(format!("saecho\0{session}\0{}", entry.text).as_bytes());
        let t_key = sha256_hex(format!("saecho\0{}", entry.text).as_bytes());
        let already = seen.iter().any(|v| v.as_str() == Some(s_key.as_str()))
            || seen_text.iter().any(|v| v.as_str() == Some(t_key.as_str()))
            || fresh.iter().any(|(_, sk, tk)| sk == &s_key || tk == &t_key);
        if !already {
            fresh.push((entry, s_key, t_key));
        }
    }

    let final_off = if !ok {
        prior
    } else if fresh.is_empty() {
        new_off
    } else if let Some(chat_store) = store {
        let digest_over = setting_usize(settings, "saecho.digest_over", DEFAULT_DIGEST_OVER, 1, 256);
        let line_chars = setting_usize(settings, "saecho.digest_line_chars", DEFAULT_DIGEST_LINE_CHARS, 40, 2000);
        let max_posts = setting_usize(settings, "saecho.max_posts_per_pass", DEFAULT_MAX_POSTS_PER_PASS, 1, 256);
        let batch = &fresh[..fresh.len().min(max_posts)];
        let capped = fresh.len() > max_posts;
        let now_s = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
        let stale = stale_span(batch, now_s);
        let all_posted = if stale.is_some() || batch.len() > digest_over {
            let body = digest_body(agent, &path, batch, line_chars, stale.as_ref());
            let idem = sha256_hex(format!("saecho-digest\0{session}\0{agent}\0{}", batch.iter().map(|(_, s, _)| s.as_str()).collect::<Vec<_>>().join(",")).as_bytes());
            let opts = PostOptions { origin: Some("fleetd".into()), idem_key: Some(idem), ..Default::default() };
            if chat_dm(chat_store, seat, SAECHO_SENDER, &body, &opts).is_ok() {
                for (_, s_key, t_key) in batch {
                    seen.push(Value::String(s_key.clone()));
                    seen_text.push(Value::String(t_key.clone()));
                }
                true
            } else {
                false
            }
        } else {
            let mut posted_all = true;
            for (entry, s_key, t_key) in batch {
                let body = format!(
                    "[sa-echo] subagent {agent} received direct owner message ({}):\n{}",
                    typed_label(entry.typed_at.as_deref()),
                    entry.text
                );
                let opts = PostOptions { origin: Some("fleetd".into()), idem_key: Some(s_key.clone()), ..Default::default() };
                if chat_dm(chat_store, seat, SAECHO_SENDER, &body, &opts).is_ok() {
                    seen.push(Value::String(s_key.clone()));
                    seen_text.push(Value::String(t_key.clone()));
                } else {
                    posted_all = false;
                    break;
                }
            }
            posted_all
        };
        if all_posted && !capped { new_off } else { prior }
    } else {
        prior
    };

    let tail = |v: Vec<Value>| v.into_iter().rev().take(SEEN_KEEP).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>();
    let doc = json!({ "agent": agent, "offset": [final_off.0, final_off.1], "seen": tail(seen), "seen_text": tail(seen_text), "session": session, "v": 2 });
    replace_atomic(&spath, pyjson::dumps_spaced(&PyJson::from(&doc)).as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| format!("saecho save: {e}"))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn transcript_candidates_rejects_traversal_in_agent_and_session() {
        let base = "/tmp/proj/s1.jsonl";
        assert!(transcript_candidates("../../etc/passwd", "s1", Some(base), None).is_empty());
        assert!(transcript_candidates("a/b", "s1", Some(base), None).is_empty());
        let cands = transcript_candidates("ag1", "/etc/evil", Some(base), None);
        assert!(cands.iter().all(|p| !p.starts_with("/etc/evil")), "absolute session must not replace base: {cands:?}");
        let cands = transcript_candidates("ag1", "../../escape", Some(base), None);
        assert!(cands.iter().all(|p| !p.to_string_lossy().contains("..")), "dotdot session must be skipped: {cands:?}");
    }

    #[test]
    fn scan_transcript_stops_at_the_last_complete_row_inside_its_limit() {
        let path = std::env::temp_dir().join(format!("fleet-echo-window-{}", std::process::id()));
        let mut file = OpenOptions::new().create_new(true).write(true).open(&path).unwrap();
        file.set_len(MAX_TRANSCRIPT_SCAN_BYTES - 1).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        std::io::Write::write_all(&mut file, b"\n\n").unwrap();
        let (_, cursor, ok) = scan_transcript(&path, (0, 0));
        assert!(ok);
        assert_eq!(cursor.0, MAX_TRANSCRIPT_SCAN_BYTES);
        assert_eq!(scan_transcript(&path, cursor).1.0, MAX_TRANSCRIPT_SCAN_BYTES + 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scan_transcript_rejects_directory_as_non_regular() {
        let dir = std::env::temp_dir().join(format!("fleet-lifecycle-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (texts, off, ok) = scan_transcript(&dir, (0, 0));
        assert!(texts.is_empty());
        assert_eq!(off, (0, 0));
        assert!(!ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saecho_sweep_with_store_digests_burst_and_advances_cursor() {
        let dir = std::env::temp_dir().join(format!("fleet-saecho-digest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let store = ChatStore::new(&chat, &dir);
        store.ensure_dirs().unwrap();
        fs::create_dir_all(chat.join("dm")).unwrap();
        let tr = dir.join("agent-ag-burst.jsonl");
        let mut content = String::new();
        for i in 1..=5 {
            let row = json!({
                "type": "user",
                "timestamp": format!("2026-12-15T12:00:0{i}Z"),
                "origin": { "kind": "human" },
                "message": { "role": "user", "content": format!("burst note {i}") },
            });
            content.push_str(&format!("{row}\n"));
        }
        fs::write(&tr, &content).unwrap();
        let meta = fs::metadata(&tr).unwrap();

        saecho_sweep_with_store(
            &chat,
            "ag-burst",
            "sess-b",
            None,
            Some(tr.to_str().unwrap()),
            "seat-b",
            Some(&store),
            None,
        )
        .unwrap();

        assert_eq!(echo_cursor(&chat, "ag-burst", "sess-b"), (meta.len(), meta.ino()));
        let dm_path = store.room_path(&fleetd_chat::store::dm_room("seat-b"));
        let rows: Vec<Value> = fs::read_to_string(&dm_path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "burst > digest_over must collapse into one digest DM: {rows:?}");
        assert_eq!(rows[0]["from"], json!(SAECHO_SENDER));
        let body = rows[0]["text"].as_str().unwrap();
        assert!(
            body.contains("held back, typed between 2026-12-15T12:00:01Z and 2026-12-15T12:00:05Z, the helper already saw these")
                && body.contains("[typed 2026-12-15T12:00:05Z] burst note 5"),
            "{body}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saecho_sweep_groups_single_stale_over_1h_into_held_back_digest() {
        let dir = std::env::temp_dir().join(format!("fleet-saecho-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let store = ChatStore::new(&chat, &dir);
        store.ensure_dirs().unwrap();
        fs::create_dir_all(chat.join("dm")).unwrap();
        let tr = dir.join("agent-ag-stale.jsonl");
        let row = json!({
            "type": "user",
            "timestamp": "2026-12-01T10:00:00Z",
            "origin": { "kind": "human" },
            "message": { "role": "user", "content": "old instruction from days ago" },
        });
        fs::write(&tr, format!("{row}\n")).unwrap();
        let meta = fs::metadata(&tr).unwrap();

        saecho_sweep_with_store(
            &chat,
            "ag-stale",
            "sess-old",
            None,
            Some(tr.to_str().unwrap()),
            "seat-old",
            Some(&store),
            None,
        )
        .unwrap();

        assert_eq!(echo_cursor(&chat, "ag-stale", "sess-old"), (meta.len(), meta.ino()));
        let dm_path = store.room_path(&fleetd_chat::store::dm_room("seat-old"));
        let rows: Vec<Value> = fs::read_to_string(&dm_path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1);
        let body = rows[0]["text"].as_str().unwrap();
        assert!(
            body.contains("held back, typed between 2026-12-01T10:00:00Z and 2026-12-01T10:00:00Z, the helper already saw these")
                && body.contains("old instruction from days ago"),
            "{body}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
