//! `directives.bind(seat, session)` (`fleetd/hooks/directives.py:bind`, Gen3 `settle_batch2_wired.rs:directives_bind`):
//! append one `{"act": "bind", "at": "<UTC>", "seat": "<seat>", "session": "<session>"}` row to
//! `<quote_check.record_file stem>.directives.jsonl` (default `<global>/.state/owner-words.directives.jsonl`)
//! whenever `session` is not already bound to `seat`, using `open_no_follow(O_APPEND)` under an exclusive flock.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use fleetd_infra::fs::{open_no_follow, read_regular, LockGuard};
use fleetd_infra::heap::Reading;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;

const K_ENABLED: &str = "owner_directives.enabled";

/// gen3 `directives.acts_path(ownerwords.record_path())`, through the one resolver its readers and `fleet chat ack` share.
pub fn acts_path(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    home_dir: Option<&str>,
) -> PathBuf {
    use fleetd_infra::ownerwords::{acts_path, record_path, RECORD_KEY};
    acts_path(&record_path(global_dir, settings.get(RECORD_KEY).and_then(Value::as_str), home_dir))
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn reject_non_regular(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("directives destination is a symlink: {}", path.display()))
        }
        Ok(meta) if meta.is_dir() => {
            Err(format!("directives destination is a directory: {}", path.display()))
        }
        Ok(meta) if !meta.is_file() => {
            Err(format!("directives destination is not a regular file: {}", path.display()))
        }
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat directives {}: {e}", path.display())),
    }
}

const DIR_CACHE_CAP: usize = 64;
const DIR_PROBE_BYTES: usize = 64;

type DirStamp = (u64, u64, u64, i128, i128, u32);

fn dir_stamp(meta: &fs::Metadata) -> DirStamp {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode())
}

struct DirBoundEntry {
    stamp: DirStamp,
    parsed_end: u64,
    tail_probe: Vec<u8>,
    sessions: HashMap<String, String>,
    trailing: HashMap<String, String>,
    approx_bytes: u64,
}

impl DirBoundEntry {
    fn latest(&self, session: &str) -> Option<&str> {
        self.trailing.get(session).or_else(|| self.sessions.get(session)).map(String::as_str)
    }
}

static DIR_BOUND_CACHE: OnceLock<Mutex<Vec<(PathBuf, DirBoundEntry)>>> = OnceLock::new();

fn dir_bound_cache() -> &'static Mutex<Vec<(PathBuf, DirBoundEntry)>> {
    DIR_BOUND_CACHE.get_or_init(Default::default)
}

pub(crate) fn census() -> Vec<Reading> {
    let base = Reading::new(
        "hooks.directives.bound_sessions",
        "settle/directives.rs:DIR_BOUND_CACHE",
        "DIR_CACHE_CAP (64) incremental directives session bindings",
    )
    .bound(DIR_CACHE_CAP);
    match DIR_BOUND_CACHE.get() {
        Some(m) => vec![base.read(m, |r, held| {
            let bytes: u64 = held.iter().map(|(_, e)| e.approx_bytes).fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        })],
        None => vec![base.entries(0).bytes(0)],
    }
}

fn approx_dir_bytes(path: &Path, sessions: &HashMap<String, String>, trailing: &HashMap<String, String>) -> u64 {
    let map_b = |m: &HashMap<String, String>| -> u64 {
        (m.capacity() * std::mem::size_of::<(String, String)>()) as u64
            + m.iter().map(|(k, v)| (k.capacity() + v.capacity()) as u64).sum::<u64>()
    };
    (path.as_os_str().len() as u64 + 192)
        .saturating_add(map_b(sessions))
        .saturating_add(map_b(trailing))
}

fn lru_put_dir(vec: &mut Vec<(PathBuf, DirBoundEntry)>, path: PathBuf, entry: DirBoundEntry) {
    vec.retain(|(p, _)| p != &path);
    while vec.len() >= DIR_CACHE_CAP {
        vec.remove(0);
    }
    vec.push((path, entry));
}

fn evict_dir_bound(path: &Path) {
    if let Some(c) = DIR_BOUND_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn fold_bind_lines(bytes: &[u8], out: &mut HashMap<String, String>) {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if map.get("act").and_then(Value::as_str) == Some("bind") {
            if let (Some(sess), Some(seat)) = (
                map.get("session").and_then(Value::as_str),
                map.get("seat").and_then(Value::as_str),
            ) {
                out.insert(sess.to_string(), seat.to_string());
            }
        }
    }
}

fn cached_latest_bound_seat(path: &Path, session: &str) -> Result<Option<String>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("stat directives {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        evict_dir_bound(path);
        return Err(format!("directives destination is not a regular file: {}", path.display()));
    }
    let stamp = dir_stamp(&meta);
    let append_candidate = {
        let mut held = dir_bound_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == path) {
            if held[pos].1.stamp == stamp {
                let ans = held[pos].1.latest(session).map(str::to_owned);
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Ok(ans);
            }
            let e = &held[pos].1;
            if e.stamp.0 == stamp.0 && e.stamp.1 == stamp.1 && stamp.2 > e.stamp.2 && e.parsed_end <= stamp.2 {
                Some((e.stamp, e.parsed_end, e.tail_probe.clone(), e.sessions.clone()))
            } else {
                held.remove(pos);
                None
            }
        } else {
            None
        }
    };

    if let Some((prev_stamp, prev_end, prev_probe, mut sessions)) = append_candidate {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut fh = match open_no_follow(path, &mut opts, true) {
            Ok(f) => f,
            Err(e) => {
                evict_dir_bound(path);
                return Err(format!("read directives {}: {e}", path.display()));
            }
        };
        if let Ok(fmeta) = fh.metadata() {
            let probe_len = prev_probe.len();
            if fmeta.is_file()
                && fmeta.dev() == prev_stamp.0
                && fmeta.ino() == prev_stamp.1
                && fmeta.len() >= prev_end
            {
                if let Some(read_start) = prev_end.checked_sub(probe_len as u64) {
                    let delta_total = fmeta.len().saturating_sub(read_start);
                    if let Ok(need) = usize::try_from(delta_total) {
                        let mut buf = Vec::with_capacity(need);
                        if fh.seek(SeekFrom::Start(read_start)).is_ok()
                            && (&mut fh).take(delta_total).read_to_end(&mut buf).is_ok()
                            && buf.len() == need
                            && &buf[..probe_len] == prev_probe.as_slice()
                        {
                            let appended = &buf[probe_len..];
                            let delta_end = appended.iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
                            if delta_end > 0 {
                                fold_bind_lines(&appended[..delta_end], &mut sessions);
                            }
                            let mut trailing = HashMap::new();
                            if delta_end < appended.len() {
                                fold_bind_lines(&appended[delta_end..], &mut trailing);
                            }
                            let (new_end, new_probe) = if delta_end > 0 {
                                let consumed = probe_len + delta_end;
                                let keep = DIR_PROBE_BYTES.min(consumed);
                                (prev_end + delta_end as u64, buf[consumed - keep..consumed].to_vec())
                            } else {
                                (prev_end, prev_probe)
                            };
                            let ans = trailing.get(session).or_else(|| sessions.get(session)).cloned();
                            let after_stamp = dir_stamp(&fmeta);
                            if fs::symlink_metadata(path)
                                .is_ok_and(|m| m.file_type().is_file() && dir_stamp(&m) == after_stamp)
                            {
                                let approx = approx_dir_bytes(path, &sessions, &trailing);
                                let mut held = dir_bound_cache().lock().unwrap_or_else(|e| e.into_inner());
                                lru_put_dir(
                                    &mut held,
                                    path.to_path_buf(),
                                    DirBoundEntry {
                                        stamp: after_stamp,
                                        parsed_end: new_end,
                                        tail_probe: new_probe,
                                        sessions,
                                        trailing,
                                        approx_bytes: approx,
                                    },
                                );
                            }
                            return Ok(ans);
                        }
                    }
                }
            }
        }
        let mut held = dir_bound_cache().lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|(p, e)| p != path || e.stamp != prev_stamp);
    }

    let bytes = read_regular(path)
        .map_err(|e| {
            evict_dir_bound(path);
            format!("read directives {}: {e}", path.display())
        })?;
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |n| n + 1);
    let mut sessions = HashMap::new();
    if end > 0 {
        fold_bind_lines(&bytes[..end], &mut sessions);
    }
    let mut trailing = HashMap::new();
    if end < bytes.len() {
        fold_bind_lines(&bytes[end..], &mut trailing);
    }
    let ans = trailing.get(session).or_else(|| sessions.get(session)).cloned();
    if let Ok(post) = fs::symlink_metadata(path) {
        if post.file_type().is_file() && dir_stamp(&post) == stamp {
            let keep = DIR_PROBE_BYTES.min(end);
            let tail_probe = bytes[end - keep..end].to_vec();
            let approx = approx_dir_bytes(path, &sessions, &trailing);
            let mut held = dir_bound_cache().lock().unwrap_or_else(|e| e.into_inner());
            lru_put_dir(
                &mut held,
                path.to_path_buf(),
                DirBoundEntry {
                    stamp,
                    parsed_end: end as u64,
                    tail_probe,
                    sessions,
                    trailing,
                    approx_bytes: approx,
                },
            );
        }
    }
    Ok(ans)
}

/// Append a `bind` row for `(seat, session)` to `owner-words.directives.jsonl` unless the latest
/// bind for `session` already names `seat`. Returns `Ok(true)` when a row was appended, `Ok(false)`
/// when deduplicated or when `seat`/`session` is empty.
pub fn bind(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: &str,
    session: &str,
    home_dir: Option<&str>,
) -> Result<bool, String> {
    if seat.is_empty() || session.is_empty() {
        return Ok(false);
    }
    let path = acts_path(global_dir, settings, home_dir);
    reject_non_regular(&path)?;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create directives dir {}: {e}", parent.display()))?;
    }

    let lock = lock_path_for(&path);
    let _guard = LockGuard::exclusive_until(&lock, Instant::now() + super::LOCK_WAIT, super::LOCK_STEP)
        .map_err(|e| format!("lock directives {}: {e}", lock.display()))?;

    if reject_non_regular(&path)?
        && cached_latest_bound_seat(&path, session)?.as_deref() == Some(seat)
    {
        return Ok(false);
    }

    let at = UtcTimestamp::now()
        .map(|ts| ts.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
    let doc = PyJson::Object(vec![
        ("act".to_string(), PyJson::str("bind")),
        ("at".to_string(), PyJson::Str(at)),
        ("seat".to_string(), PyJson::str(seat)),
        ("session".to_string(), PyJson::str(session)),
    ]);
    let line = format!("{}\n", pyjson::dumps_spaced(&doc));

    let mut file = open_no_follow(
        &path,
        OpenOptions::new().append(true).create(true).mode(0o600),
        true,
    )
    .map_err(|e| format!("open directives {}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("append directives {}: {e}", path.display()))?;
    if let Ok(post) = file.metadata() {
        if post.is_file() {
            let new_stamp = dir_stamp(&post);
            let mut held = dir_bound_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, _)| p == &path) {
                let can_advance = held[pos].1.stamp.0 == new_stamp.0
                    && held[pos].1.stamp.1 == new_stamp.1
                    && held[pos].1.parsed_end == held[pos].1.stamp.2
                    && new_stamp.2 == held[pos].1.stamp.2.saturating_add(line.len() as u64);
                if can_advance {
                    let entry = &mut held[pos].1;
                    entry.sessions.insert(session.to_string(), seat.to_string());
                    entry.trailing.clear();
                    entry.parsed_end = new_stamp.2;
                    let mut combined_tail = Vec::with_capacity(entry.tail_probe.len() + line.len());
                    combined_tail.extend_from_slice(&entry.tail_probe);
                    combined_tail.extend_from_slice(line.as_bytes());
                    let keep = DIR_PROBE_BYTES.min(combined_tail.len());
                    entry.tail_probe = combined_tail[combined_tail.len() - keep..].to_vec();
                    entry.stamp = new_stamp;
                    entry.approx_bytes = approx_dir_bytes(&path, &entry.sessions, &entry.trailing);
                }
            }
        }
    }
    Ok(true)
}

/// Settle a non-blocked `UserPromptSubmit`'s session binding (`directives.settle_prompt` / Gen3
/// `settle.rs:prompt_effects` `directives_bind`). Fail-open: a write error costs only itself.
pub(crate) fn bind_prompt(env: &super::record::Env<'_>, s: &super::Settlement) {
    let enabled = env
        .settings
        .get(K_ENABLED)
        .or_else(|| crate::facts::catalog_default(K_ENABLED))
        .is_none_or(super::truthy);
    if !enabled || s.payload.get("agent_id").is_some_and(super::truthy) {
        return;
    }
    let Some(seat) = s.chat_name.as_deref().filter(|n| !n.is_empty()) else {
        return;
    };
    let Some(session) = s
        .payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    let _ = bind(env.global_dir, env.settings, seat, session, env.home);
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn reject_non_regular_refuses_symlinks_and_directories() {
        let root = std::env::temp_dir().join(format!("fleet-directives-hardening-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let file = root.join("regular.jsonl");
        fs::write(&file, "").unwrap();
        let link = root.join("link.jsonl");
        symlink(&file, &link).unwrap();

        assert_eq!(reject_non_regular(&root.join("missing.jsonl")), Ok(false));
        assert_eq!(reject_non_regular(&file), Ok(true));
        assert!(reject_non_regular(&link).unwrap_err().contains("symlink"));
        assert!(reject_non_regular(&root).unwrap_err().contains("directory"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn g2_directives_bind_caches_at_rest_and_reads_append_delta() {
        let root = std::env::temp_dir().join(format!("g5-g2-dir-bind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".state")).unwrap();
        let settings = BTreeMap::new();
        let path = acts_path(&root, &settings, None);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..4000 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "act": "bind",
                        "at": "2026-12-14T00:00:00Z",
                        "seat": format!("seat-fill-{i:04}"),
                        "session": format!("sess-fill-{i:04}"),
                    })
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "act": "bind",
                    "at": "2026-12-14T00:00:00Z",
                    "seat": "seat-alpha",
                    "session": "sess-alpha",
                })
            )
            .unwrap();
        }
        let file_len = fs::metadata(&path).unwrap().len();
        assert!(file_len > 350_000, "fixture should be > 350 KiB, got {file_len}");

        // Warm cache.
        assert_eq!(bind(&root, &settings, "seat-alpha", "sess-alpha", None), Ok(false));

        // At rest: 5 repeat bind checks must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(bind(&root, &settings, "seat-alpha", "sess-alpha", None), Ok(false));
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest directives::bind must read 0 file bytes, got {rest_rchar}");

        // Append 1 new bind row externally: must read only O(delta).
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "act": "bind",
                    "at": "2026-12-14T00:01:00Z",
                    "seat": "seat-beta",
                    "session": "sess-beta",
                })
            )
            .unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(bind(&root, &settings, "seat-beta", "sess-beta", None), Ok(false));
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 16 << 10,
            "incremental append in directives::bind must read < 16 KiB (not full {file_len} B), got {append_rchar}"
        );

        // Truncate/replace inode: rebind seat-alpha must detect truncation and append.
        let replacement = root.join(".state/dir.tmp");
        fs::write(
            &replacement,
            serde_json::json!({
                "act": "bind",
                "at": "2026-12-14T00:02:00Z",
                "seat": "seat-other",
                "session": "sess-alpha",
            })
            .to_string()
                + "\n",
        )
        .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(bind(&root, &settings, "seat-alpha", "sess-alpha", None), Ok(true));
        assert_eq!(bind(&root, &settings, "seat-alpha", "sess-alpha", None), Ok(false));

        // Symlink must fail closed.
        let target = root.join(".state/real.jsonl");
        fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(bind(&root, &settings, "seat-alpha", "sess-alpha", None).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
