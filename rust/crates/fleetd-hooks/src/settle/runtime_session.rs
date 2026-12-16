//! The runtime-session link (gen3 fleetd/hooks/record.py `note_runtime_session`, fired for every seat event from
//! fleetd/hooks/policy.py `_observe`:322 once the answer has left).
//!
//! A natively joined seat's chat session is its key's session (the roster row's `session`, `native_binding.session_id`),
//! but its hooks write counters.json under the harness's own session (Claude's session id, agy's conversationId). The link
//! `<global>/.state/reflex-state/<canonical>/runtime-session.json` = `{"v": 1, "session_id": <harness session>}` joins
//! the two, so duty 2's `hook_record`/`hook_edges` and the chat wait's `turn_running` read the conversation running
//! now. It is re-pointed at every hook event whose harness session differs from the one it names, so it follows a
//! restart, a resume, a cleared or a new conversation at the seat's next event. Fail-open: a link that cannot be read or
//! written costs only itself, never the hook.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::fs::{read_no_follow_meta, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;

/// The link's file name inside the canonical session's reflex-state dir.
pub const FILE: &str = "runtime-session.json";

const CACHE_CAP: usize = 256;
const RACY_NS: i64 = 2_000_000_000;
const MAX_LINK_BYTES: u64 = 64 * 1024;

type LinkStamp = (u64, u64, u64, i64, i64);
type LinkCacheMap = HashMap<PathBuf, (LinkStamp, String)>;

static RUNTIME_SESSION_CACHE: OnceLock<Mutex<LinkCacheMap>> = OnceLock::new();

fn settled_link_stamp(meta: &std::fs::Metadata) -> Option<LinkStamp> {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta.mtime().checked_mul(1_000_000_000)?.checked_add(meta.mtime_nsec())?;
    let ctime_ns = meta.ctime().checked_mul(1_000_000_000)?.checked_add(meta.ctime_nsec())?;
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

/// Process-wide heap census reading for the settled stat-keyed runtime-session link cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, shallow_hash, Reading};
    let Some(cache) = RUNTIME_SESSION_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "hooks.settle.runtime_session",
        "settle/runtime_session.rs:RUNTIME_SESSION_CACHE",
        "CACHE_CAP",
    )
    .bound(CACHE_CAP)
    .read(cache, |r, held| {
        let bytes: usize = shallow_hash(held)
            + held
                .iter()
                .map(|(p, (_, sid))| bytes_of(p) as usize + sid.capacity() + 64)
                .sum::<usize>();
        r.entries(held.len()).bytes(bytes as u64)
    })]
}

/// gen3 `_seat.chat_session`'s canonical half: the proved caller's key session when its principal joined natively
/// (`context["native_joined"]`), else none (its chat session is the harness session itself, so nothing is linked).
pub fn canonical_of(caller: Option<&Value>) -> Option<String> {
    let caller = caller?;
    if caller.get("native_joined").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    caller.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// gen3 `note_runtime_session(canonical, runtime)`: point the canonical session's link at `runtime`. Nothing is
/// written when either is empty, they are the same session, or the link already names `runtime`. Uses a settled
/// stat-keyed memo (2 s racy-clean window) so unchanged links skip disk reads while any external move or recent
/// write is always read fresh from disk. True when the link was written.
pub fn note(global_dir: &Path, canonical: &str, runtime: &str) -> bool {
    if canonical.is_empty() || runtime.is_empty() || canonical == runtime {
        return false;
    }
    let dir = super::session_dir(global_dir, canonical);
    let path = dir.join(FILE);
    let pre_stamp = std::fs::symlink_metadata(&path)
        .ok()
        .as_ref()
        .and_then(settled_link_stamp);
    if let Some(stamp) = pre_stamp {
        if let Ok(guard) = RUNTIME_SESSION_CACHE.get_or_init(Default::default).lock() {
            if let Some((held_stamp, held_sid)) = guard.get(&path) {
                if *held_stamp == stamp && held_sid == runtime {
                    return false;
                }
            }
        }
    }
    let current = read_no_follow_meta(&path, MAX_LINK_BYTES, false)
        .ok()
        .and_then(|(b, cut, meta)| {
            if cut {
                return None;
            }
            let sid = pyjson::loads(&String::from_utf8(b).ok()?)
                .and_then(|doc| doc.get("session_id").and_then(PyJson::as_str).map(str::to_owned))?;
            Some((sid, meta))
        });
    if let Some((cur_sid, meta)) = current {
        if let Some(stamp) = settled_link_stamp(&meta) {
            if let Ok(mut guard) = RUNTIME_SESSION_CACHE.get_or_init(Default::default).lock() {
                if guard.len() >= CACHE_CAP && !guard.contains_key(&path) {
                    guard.clear();
                }
                guard.insert(path.clone(), (stamp, cur_sid.clone()));
            }
        }
        if cur_sid == runtime {
            return false;
        }
    }
    if !dir.is_dir() {
        use std::os::unix::fs::DirBuilderExt;
        if std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).is_err() {
            return false;
        }
    }
    // Python `json.dumps({"v": 1, "session_id": sid}) + "\n"`: default separators, ensure_ascii.
    let body = pyjson::dumps_spaced(&PyJson::obj([("v", PyJson::int(1)), ("session_id", PyJson::str(runtime))])) + "\n";
    let wrote = replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 }).is_ok();
    if wrote {
        if let Ok(mut guard) = RUNTIME_SESSION_CACHE.get_or_init(Default::default).lock() {
            guard.remove(&path);
        }
    }
    wrote
}
