//! The setup the hooks tests share: a caller list that knows nobody, a folder that goes when the test ends, one call to a
//! duty, and the slot that hands a rule's facts to an engine made earlier.
//!
//! A copy is where one file's setup starts to differ from the rest without anyone meaning it, and every copy is
//! compiled again. A test that needs more than this keeps its own fixture; a test's asserts never move here.
//!
//! For a fresh folder by tag use `Home` (home.rs): its parent is the test's own too.
#![allow(dead_code)]

use fleetd_hooks::host::FactHost;
use fleetd_infra::duty::{Call, Duty, Refusal, Roster};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A roster that could not be read: every name is UNKNOWN.
pub struct NoRoster;

impl Roster for NoRoster {
    fn known(&self, _name: &str) -> Option<bool> {
        None
    }
}

/// A folder the test made, removed on drop.
pub struct Dir(pub PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The same, for a test that names its folder `root`.
pub struct Root {
    pub root: PathBuf,
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One call by nobody the roster knows, with `secs` of patience.
pub trait AskDuty {
    fn ask_op(&self, op: &str, request: &Map<String, Value>, secs: u64) -> Result<Value, Refusal>;
}

impl<D: Duty + ?Sized> AskDuty for D {
    fn ask_op(&self, op: &str, request: &Map<String, Value>, secs: u64) -> Result<Value, Refusal> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        self.call(&Call { op, request, caller: None, roster: &NoRoster, deadline })
    }
}

/// Every string in `value`, a string that holds JSON opened too.
pub fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(inner @ (Value::Object(_) | Value::Array(_))) => strings(&inner, out),
            _ => out.push(s.clone()),
        },
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// Wait until each piece of after-work the duty took has run or was refused.
pub fn after_work_done(duty: &fleetd_hooks::duty::HooksDuty) {
    let done = |s: Value| {
        let n = |key: &str| s[key].as_u64().unwrap_or(0);
        s["jobs"].as_u64() == Some(0) && n("ran") + n("refused") >= n("submitted")
    };
    crate::wait::until("the after-work to finish", || {
        done(duty.after_pool().short_snapshot()) && done(duty.after_pool().slow_snapshot())
    });
}

thread_local! {
    /// The facts the next rule run on this thread reads ([`FactSlotGuard`]).
    pub static NEXT_FACTS: RefCell<Option<Box<dyn FactHost>>> = const { RefCell::new(None) };
}

/// Holds one run's facts in the slot, and empties it on drop.
pub struct FactSlotGuard;

impl FactSlotGuard {
    pub fn install(facts: Box<dyn FactHost>) -> Self {
        NEXT_FACTS.with(|slot| *slot.borrow_mut() = Some(facts));
        Self
    }
}

impl Drop for FactSlotGuard {
    fn drop(&mut self) {
        NEXT_FACTS.with(|slot| *slot.borrow_mut() = None);
    }
}
