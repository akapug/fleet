//! Shared lower-layer authority/session gate serializing `identity.revoke` against
//! overlapping `chat.wait` final-look + bounded wire send.
//!
//! Lock order (deadlock-free by construction):
//! 1. `session_gate` (lexicographically sorted session IDs for multi-session revoke; single session ID for wait).
//! 2. SQLite identity-store writer lock (only acquired by `identity.revoke` AFTER holding this gate).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

#[derive(Default)]
struct GateState {
    readers: usize,
    writer: bool,
    writers_waiting: usize,
}

struct Gate {
    mu: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            mu: Mutex::new(GateState::default()),
            cv: Condvar::new(),
        }
    }

    fn lock_read(self: &Arc<Self>) -> SessionReadGuard {
        let mut s = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        while s.writer || s.writers_waiting > 0 {
            s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.readers += 1;
        SessionReadGuard(Arc::clone(self))
    }

    fn lock_write(self: &Arc<Self>) -> SessionWriteGuard {
        let mut s = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        s.writers_waiting += 1;
        while s.writer || s.readers > 0 {
            s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.writers_waiting -= 1;
        s.writer = true;
        SessionWriteGuard(Arc::clone(self))
    }
}

/// Owned shared-read guard for one `(state_root, session_id)` gate.
pub struct SessionReadGuard(Arc<Gate>);

impl Drop for SessionReadGuard {
    fn drop(&mut self) {
        let mut s = self.0.mu.lock().unwrap_or_else(|e| e.into_inner());
        s.readers = s.readers.saturating_sub(1);
        if s.readers == 0 {
            self.0.cv.notify_all();
        }
    }
}

/// Owned exclusive-write guard for one `(state_root, session_id)` gate.
pub struct SessionWriteGuard(Arc<Gate>);

impl Drop for SessionWriteGuard {
    fn drop(&mut self) {
        let mut s = self.0.mu.lock().unwrap_or_else(|e| e.into_inner());
        s.writer = false;
        self.0.cv.notify_all();
    }
}

/// Owned exclusive-write guards for a sorted set of sessions.
pub struct SessionWriteGuards(#[allow(dead_code)] Vec<SessionWriteGuard>);

type GateMap = HashMap<(PathBuf, String), Weak<Gate>>;

fn table() -> &'static Mutex<GateMap> {
    static TABLE: OnceLock<Mutex<GateMap>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn norm_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn gate_for(root: &Path, session_id: &str) -> Arc<Gate> {
    let key = (norm_root(root), session_id.to_owned());
    let mut map = table().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(live) = map.get(&key).and_then(Weak::upgrade) {
        return live;
    }
    map.retain(|_, w| w.strong_count() > 0);
    let gate = Arc::new(Gate::new());
    map.insert(key, Arc::downgrade(&gate));
    gate
}

/// Acquire the shared read gate for `(state_root, session_id)` (held across final authority check + bounded wire send).
pub fn enter_read(state_root: &Path, session_id: &str) -> SessionReadGuard {
    gate_for(state_root, session_id).lock_read()
}

/// Acquire exclusive write gates for every session in `session_ids`, deduplicated and sorted lexicographically.
pub fn enter_write_many(state_root: &Path, session_ids: &[String]) -> SessionWriteGuards {
    let mut sorted: Vec<String> = session_ids.to_vec();
    sorted.sort();
    sorted.dedup();
    let root = norm_root(state_root);
    let mut guards = Vec::with_capacity(sorted.len());
    for sid in &sorted {
        guards.push(gate_for(&root, sid).lock_write());
    }
    SessionWriteGuards(guards)
}

/// The session gates: one weak entry per (root, session) entered, the dead pruned at each new entry.
#[cfg(target_os = "linux")]
pub fn heap_census() -> Vec<crate::heap::Reading> {
    vec![crate::heap::Reading::new("infra.session_gates", "session_gate.rs:TABLE", "live sessions (dead pruned on entry)").read(table(), |r, map| r.of(map.len(), map))]
}
