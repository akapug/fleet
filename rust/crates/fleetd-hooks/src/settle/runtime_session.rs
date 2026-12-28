//! A natively joined seat's chat session is its key's session (the roster row's `session`, `native_binding.session_id`),
//! but its hooks write counters.json under the harness's own session (Claude's session id, agy's conversationId). The link
//! `<global>/.state/reflex-state/<canonical>/runtime-session.json` = `{"v": 1, "session_id": <harness session>}` joins
//! the two, so duty 2's `hook_record`/`hook_edges` and the chat wait's `turn_running` read the conversation running
//! now. It is re-pointed at every hook event whose harness session differs from the one it names, so it follows a
//! restart, a resume, a cleared or a new conversation at the seat's next event. Fail-open: a link that cannot be read or
//! written costs only itself, never the hook.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::filecache::{meta_stamp, FileStamp, StatCache};
use fleetd_infra::fs::{read_no_follow_meta, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;

/// The link's file name inside the canonical session's reflex-state dir.
pub const FILE: &str = "runtime-session.json";

const CACHE_CAP: usize = 256;
const MAX_LINK_BYTES: u64 = 64 * 1024;

static RUNTIME_SESSION_CACHE: OnceLock<Mutex<StatCache<PathBuf, String>>> = OnceLock::new();

fn runtime_session_cache() -> &'static Mutex<StatCache<PathBuf, String>> {
    RUNTIME_SESSION_CACHE.get_or_init(|| Mutex::new(StatCache::new(CACHE_CAP)))
}

fn settled_link_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    let (stamp, settled) = meta_stamp(meta);
    settled.then_some(stamp)
}

/// Process-wide heap census reading for the settled stat-keyed runtime-session link cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, Reading};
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
        let bytes: usize = held.shallow_bytes()
            + held
                .iter()
                .map(|(p, _, sid, _)| bytes_of(p) as usize + sid.capacity() + 64)
                .sum::<usize>();
        r.entries(held.len()).bytes(bytes as u64)
    })]
}

pub fn canonical_of(caller: Option<&Value>) -> Option<String> {
    let caller = caller?;
    if caller.get("native_joined").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    caller.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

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
        if let Ok(mut guard) = runtime_session_cache().lock() {
            if guard.get_matching(&path, &stamp).is_some_and(|sid| sid == runtime) {
                return false;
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
            if let Ok(mut guard) = runtime_session_cache().lock() {
                guard.put(path.clone(), stamp, cur_sid.clone(), 0);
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
        if let Ok(mut guard) = runtime_session_cache().lock() {
            guard.remove(&path);
        }
    }
    wrote
}
