//! Read twice: as this crate's own `#[cfg(test)] mod custody_fixtures` (lib.rs), which `src/wallhandoff.rs`'s
//! `estate_teeth` re-exports, and by the suite's `tests/actuator.rs` through its `#[path]` include. Both
//! builds name the crate's types as `fleetd_tasks::…` (lib.rs declares `extern crate self as fleetd_tasks`).
//!
//! Two things differed between the two copies and stay PARAMETERS, not a silent pick: the directory a test
//! root is made in (`root_with`'s `mk`), and whether the reader re-dates its answer on every call
//! (`Reader::new` answers the doc as dated; `Reader::dated` re-dates it, as the live reader does).

#![allow(dead_code)]

use fleetd_tasks::settings::Settings;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Seconds since the epoch, as the fixtures date a reading.
pub(crate) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// A state root made by `mk`, with `settings.json` holding `extra` merged over the defaults, and the
/// settings it loads to.
pub(crate) fn root_with(mk: impl Fn() -> std::path::PathBuf, extra: Value) -> (std::path::PathBuf, Settings) {
    let root = mk();
    let doc = match extra {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    std::fs::write(
        root.join("settings.json"),
        fleetd_infra::json::encode(&Value::Object(doc)).unwrap(),
    )
    .unwrap();
    let settings = Settings::load(&root).expect("settings load");
    (root, settings)
}

pub(crate) fn reading(rows: Value, seats: Value, pools: Value) -> Value {
    json!({
        "complete": true,
        "at": now(),
        "valid_until": now() + 30.0,
        "rows": rows,
        "seats": seats,
        "pools": pools,
        "policy_rev": 1,
        "policy": {
            "custody.any_project_seats": [],
            "capacity.provider_families": ["anthropic=claude", "codex=codex"],
        },
    })
}

pub(crate) fn row(id: &str, owner: Value, status: &str) -> (String, Value) {
    (
        id.to_owned(),
        json!({"project": "proj", "status": status, "owner": owner, "refs": [],
               "title": format!("task {id}"), "kind": "task"}),
    )
}

pub(crate) fn seat(name: &str, family: &str) -> (String, Value) {
    (
        name.to_owned(),
        json!({"project": "proj", "family": family, "running": 0, "width": 6,
               "parked": false, "walled": false, "program_alive": true, "requests": 0,
               "running_rows": [], "finished_rows": []}),
    )
}

/// A shared pool a `claude` family seat draws from, with `left` percent measured.
pub(crate) fn pool(left: f64) -> Value {
    json!([{"family": "claude", "scope": "shared", "left_pct": left,
            "valid_until": now() + 300.0, "state": "ON PACE", "quota_known": true}])
}

/// A fixture reader: the doc it answers, and how many times it was called.
#[derive(Clone)]
pub(crate) struct Reader {
    doc: Arc<Mutex<Value>>,
    calls: Arc<Mutex<usize>>,
    redate: bool,
}

impl Reader {
    /// Answers the doc exactly as it was given, dated when the estate was built.
    pub(crate) fn new(doc: Value) -> Reader {
        Reader {
            doc: Arc::new(Mutex::new(doc)),
            calls: Arc::new(Mutex::new(0)),
            redate: false,
        }
    }
    /// Each call answers the doc dated at that call, as the live reader does: a doc dated once, when the
    /// estate was built, went stale under the claims of a slow run ("custody evidence stale or undated").
    pub(crate) fn dated(doc: Value) -> Reader {
        Reader {
            doc: Arc::new(Mutex::new(doc)),
            calls: Arc::new(Mutex::new(0)),
            redate: true,
        }
    }
    pub(crate) fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
    pub(crate) fn set(&self, doc: Value) {
        *self.doc.lock().unwrap() = doc;
    }
    pub(crate) fn port(&self) -> impl Fn() -> Result<Value, String> + Send + Sync + 'static {
        let (doc, calls, redate) = (self.doc.clone(), self.calls.clone(), self.redate);
        move || {
            *calls.lock().unwrap() += 1;
            let mut answer = doc.lock().unwrap().clone();
            if redate {
                answer["at"] = json!(now());
                answer["valid_until"] = json!(now() + 30.0);
                for pool in answer["pools"].as_array_mut().into_iter().flatten() {
                    pool["valid_until"] = json!(now() + 300.0);
                }
            }
            Ok(answer)
        }
    }
}

/// An effect owner that records every delivery and answers `reply`.
#[derive(Clone)]
pub(crate) struct Effects {
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    reply: Arc<Mutex<Value>>,
}

impl Effects {
    pub(crate) fn new() -> Effects {
        Effects {
            seen: Arc::new(Mutex::new(Vec::new())),
            reply: Arc::new(Mutex::new(json!({"state": "OK"}))),
        }
    }
    pub(crate) fn seen(&self) -> Vec<(String, Value)> {
        self.seen.lock().unwrap().clone()
    }
    /// Answers `reply` from now on (the effect owner's own reply, as a test sets it).
    pub(crate) fn answer(&self, reply: Value) {
        *self.reply.lock().unwrap() = reply;
    }
    pub(crate) fn fail(&self) {
        *self.reply.lock().unwrap() = json!({"state": "FAIL", "why": "effect owner refused"});
    }
    pub(crate) fn port(&self) -> impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static {
        let (seen, reply) = (self.seen.clone(), self.reply.clone());
        move |id: &str, body: &Value| {
            seen.lock().unwrap().push((id.to_owned(), body.clone()));
            Ok(reply.lock().unwrap().clone())
        }
    }
}

pub(crate) fn store_doc(root: &Path) -> Value {
    fleetd_infra::json::decode(&std::fs::read(root.join("custody.json")).expect("the custody store exists"))
        .expect("the custody store reads")
}

pub(crate) fn lease_seat(doc: &Value, row_id: &str) -> Option<String> {
    doc["leases"][row_id]["seat"].as_str().map(str::to_owned)
}

pub(crate) fn state_of(answer: &Value) -> &str {
    answer["state"].as_str().unwrap_or("<none>")
}

pub(crate) fn u64_of(v: &Value) -> u64 {
    v.as_u64().expect("a revision count")
}

pub(crate) fn policy_rev(snap: &Value) -> u64 {
    snap["policy_rev"].as_u64().unwrap_or(1)
}
