
use crate::actuator::Actuator;
use crate::record;
use crate::settings::Settings;
use crate::union;
use crate::{archive, clock};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::json;
use fleetd_seats::lifecycle;
use fleetd_seats::record::Register;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use fleetd_infra::json::truthy;

const POLICY_KEYS: [&str; 14] = [
    "actuators.enabled",
    "subagent_cap.default",
    "subagent_cap.by_family",
    "seats.native_family",
    "capacity.provider_families",
    "vendorread.antigravity_model_groups",
    "stopguard.slots_memo_s",
    "evenpace.snapshot_name",
    "seats.wall_park_enabled",
    "custody.headroom_floor_pct",
    "plan.reliability_low",
    "plan.reliability_window_s",
    "plan.reliability_weights",
    "plan.reliability_floor",
];

const CLAIM_KEYS: [&str; 1] = ["custody.any_project_seats"];

const SLOTS_MEMO_VERSION: u64 = 1;

const WIDTHS: [(&str, u64); 7] = [
    ("kimi", 1),
    ("k31", 1),
    ("flash", 12),
    ("deepseek", 12),
    ("codex", 6),
    ("claude", 6),
    ("anthropic", 6),
];

/// Initial byte capacity for the reused compact-JSON hashing buffer in `Estate::project_rows`:
/// sized above a typical projected task row so cold readings avoid repeated reallocations while
/// keeping per-call scratch memory bounded.
const ROW_HASH_BUF_CAPACITY: usize = 4096;

#[derive(Clone, Debug)]
pub struct Domain {
    /// `<state root>` (`<global>/fleetd-front`): `seats/` holds this tree's seat records.
    pub state_root: PathBuf,
    /// The chat store directory (`<state root>/<fleetd.chat_dir>`), for the wake/notice effects.
    pub chat_dir: PathBuf,
}

impl Domain {
    /// The seat duty over this domain's records, roster and rest state: what answers "who is this seat now" for a router
    /// that stored a name earlier ([`fleetd_seats::duty::SeatsDuty::who_is_now`]).
    pub(crate) fn seats(&self, global: &Path) -> fleetd_seats::duty::SeatsDuty {
        fleetd_seats::duty::SeatsDuty::new(global, &self.state_root, Some(self.chat_dir.clone()))
    }
}

#[derive(Default)]
struct RowRevCache {
    finished_view: Option<Arc<union::View>>,
    finished: Arc<BTreeMap<String, Vec<String>>>,
    revs: BTreeMap<String, (Arc<crate::ledger::Row>, Value, Value)>,
}

/// What the reading and effect ports share: the estate's paths and the task folds (`crate::Folds`): the duty's own,
/// shared through an `Arc` so the Actuator's 'static ports never borrow the duty and never keep a second copy of
/// the task estate.
struct Estate {
    /// The fleet global dir (`Tasks::root`): `settings.json`, `.state/` (memos, rest, freeze, even-pace), `seats/`
    /// (the old records tree the register imports from), `custody.json` (the store, via `Actuator::open`).
    root: PathBuf,
    domain: Domain,
    folds: Arc<crate::Folds>,
    /// Lightweight per-`Arc<Row>` revision cache (`(Arc<Row>, native_rev, source_rev)`) and cached finished-row
    /// index so repeated readings skip re-hashing unchanged rows and fail-fast seat checks never hash rows first.
    rows_cache: Mutex<RowRevCache>,
}

/// Bit-exact structural JSON equality for row revision cache reuse across fresh `Arc<Row>`
/// allocations (unsealed/rewritten ledger refolds and rebuilt `current_with_native` overlays):
/// distinguishes integer vs float (`1` vs `1.0`) and signed zero (`-0.0` vs `0.0`) so identical
/// rows always produce identical `serde_json` encodings.
fn value_bit_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x == y && (!x.is_f64() || x.as_f64().map(f64::to_bits) == y.as_f64().map(f64::to_bits))
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(u, v)| value_bit_eq(u, v))
        }
        (Value::Object(x), Value::Object(y)) => map_bit_eq(x, y),
        _ => false,
    }
}

fn map_bit_eq(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|((ka, va), (kb, vb))| {
        if ka == kb {
            value_bit_eq(va, vb)
        } else {
            b.get(ka).is_some_and(|vb| value_bit_eq(va, vb))
        }
    })
}

impl Estate {
    fn new(root: &Path, domain: Domain, folds: Arc<crate::Folds>) -> Estate {
        Estate {
            root: root.to_path_buf(),
            domain,
            folds,
            rows_cache: Mutex::new(RowRevCache::default()),
        }
    }

    /// `queue_pull.read_tasks`' row source over this estate's own union reader: the routed union's view with the
    /// native record's rows laid over (the same fold `Tasks::task_rows` answers).
    fn task_view(&self, st: &Settings) -> Result<Arc<union::View>, String> {
        // The duty's own reads save the checkpoint (Tasks::union_rows/task_union); the actuator's never do.
        self.folds.task_union(&self.root, st, false).map(|(view, _)| view)
    }

    /// Finished row ids grouped by owner for `view`, cached by `Arc<union::View>` pointer identity.
    fn finished_for(&self, view: &Arc<union::View>) -> Arc<BTreeMap<String, Vec<String>>> {
        {
            let cache = self.rows_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .finished_view
                .as_ref()
                .is_some_and(|prev| Arc::ptr_eq(prev, view))
            {
                return Arc::clone(&cache.finished);
            }
        }
        let mut finished: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (rid, row) in view.iter() {
            let status = row.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "closed" | "done" | "cancelled") {
                if let Some(owner) = row.get("owner").and_then(Value::as_str) {
                    finished.entry(owner.to_owned()).or_default().push(rid.clone());
                }
            }
        }
        let finished = Arc::new(finished);
        let mut cache = self.rows_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.finished_view = Some(Arc::clone(view));
        cache.finished = Arc::clone(&finished);
        finished
    }

    /// Project `view` into `task_reading` rows with `id`, `native_rev`, and `source_rev`, reusing cached
    /// `(native_rev, source_rev)` pairs for every unchanged row (`Arc::ptr_eq` O(1) fast path plus
    /// bit-exact structural fallback across refolded or overlaid `Arc<Row>` allocations) and streaming
    /// sorted JSON without cloning.
    fn project_rows(&self, view: &Arc<union::View>) -> Map<String, Value> {
        let mut cache = self.rows_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut hash_buf = Vec::with_capacity(ROW_HASH_BUF_CAPACITY);
        let mut rows = Map::new();
        let mut next_revs = BTreeMap::new();
        for (rid, row) in view.iter() {
            let mut value = (**row).clone();
            value.insert("id".into(), Value::String(rid.clone()));
            let (native_rev, source_rev) = match cache.revs.get(rid) {
                Some((cached_row, native, source))
                    if Arc::ptr_eq(cached_row, row) || map_bit_eq(cached_row, row) =>
                {
                    (native.clone(), source.clone())
                }
                _ => {
                    #[cfg(test)]
                    ROW_REVS_HASHED.with(|n| n.set(n.get() + 1));
                    let native_rev = if value.get("state").is_some_and(|s| !s.is_null())
                        && value
                            .get("native_revision")
                            .is_some_and(|r| !r.is_null())
                    {
                        value.get("native_revision").cloned().unwrap_or(Value::Null)
                    } else {
                        revision_map_with_buf(&value, &mut hash_buf)
                    };
                    value.insert("native_rev".into(), native_rev.clone());
                    let source_rev = revision_map_with_buf(&value, &mut hash_buf);
                    (native_rev, source_rev)
                }
            };
            value.insert("native_rev".into(), native_rev.clone());
            value.insert("source_rev".into(), source_rev.clone());
            next_revs.insert(rid.clone(), (Arc::clone(row), native_rev, source_rev));
            rows.insert(rid.clone(), Value::Object(value));
        }
        cache.revs = next_revs;
        rows
    }
}

#[derive(Default)]
struct OutboxHold {
    snap: Option<Arc<Value>>,
    fp: Option<(usize, usize, usize, usize)>,
    cursor: Option<String>,
}

/// The bound custody owner: the Actuator with this estate's ports, plus the estate itself for planning reads.
pub struct Custody { actuator: Actuator, estate: Arc<Estate>, outbox: Mutex<OutboxHold> }

impl Custody {
    /// Bind the actuator over `root` (the fleet global dir) with `domain`'s seat/chat paths, over task folds of its own.
    pub fn open(root: &Path, domain: &Domain, st: &Settings) -> Custody {
        Custody::over(root, domain, st, Arc::new(crate::Folds::default()))
    }

    /// Bind the actuator over `root` reading the task folds `folds`: the duty's own (`Tasks::with_custody`).
    pub(crate) fn over(root: &Path, domain: &Domain, st: &Settings, folds: Arc<crate::Folds>) -> Custody {
        let estate = Arc::new(Estate::new(root, domain.clone(), folds));
        let (read_estate, effect_estate) = (Arc::clone(&estate), Arc::clone(&estate));
        Custody {
            actuator: Actuator::open(root, st)
                .with_domain(domain.clone())
                .reading(move || reading(&read_estate))
                .effect(move |key, body| effect_inner(&effect_estate, key, body)),
            estate,
            outbox: Mutex::new(OutboxHold::default()),
        }
    }

    pub(crate) fn actuator(&self) -> &Actuator {
        &self.actuator
    }

    fn snap(&self) -> Value { self.actuator.snapshot() }

    /// The task settings, once per pass (outside one, every call loads them).
    fn task_settings(&self) -> Result<Settings, String> {
        match crate::custody::in_pass(self.actuator.store_path(), |p| p.settings(&self.estate.root)) {
            Some(got) => got,
            None => Settings::load(&self.estate.root),
        }
    }

    fn held_or_snap(&self, now: f64) -> Arc<Value> {
        let fp = self.actuator.fingerprint().ok();
        {
            let mut hold = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(c), Some(s)) = (fp, hold.fp) {
                if c == s {
                    if let Some(saved) = hold.snap.as_mut() {
                        if saved["state"].as_str() == Some("OK") {
                            #[cfg(test)]
                            if Arc::strong_count(saved) > 1 {
                                SNAP_CLONES.with(|n| n.set(n.get() + 1));
                            }
                            Self::redate_snap_in_place(Arc::make_mut(saved), now);
                            return Arc::clone(saved);
                        }
                    }
                }
            }
        }
        let fresh = Arc::new(self.snap());
        let mut hold = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        (hold.snap, hold.fp) = if fresh["state"].as_str() == Some("OK") {
            (Some(Arc::clone(&fresh)), self.actuator.fingerprint().ok())
        } else {
            (None, None)
        };
        fresh
    }

    fn refresh_hold_fp(&self) {
        let mut hold = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        if hold.snap.is_some() {
            match self.actuator.fingerprint() { Ok(fp) => hold.fp = Some(fp), Err(_) => { hold.snap = None; hold.fp = None; } }
        }
    }

    pub fn outbox_tick(&self, now: f64) -> Value {
        // One pass, one document: every read below (retry_pending, the fingerprint and its re-stamp, the fold,
        // expire_leases, refill_on's settings and claim) answers from the pass's copy, refreshed under the lock by
        // each change it makes. Settings are cached for the pass only, so a change is seen by the next tick.
        crate::custody::pass_scope(self.actuator.store_path(), || self.tick(now))
    }

    fn tick(&self, now: f64) -> Value {
        let _ = self.actuator.retry_pending(16);
        let snapshot = self.held_or_snap(now);
        let (mut picked, mut refilled) = (None, Value::Null);
        if snapshot["state"].as_str() == Some("OK") {
            let _ = self.actuator.expire_leases(Some(snapshot.as_ref()), None, false);
            let mut candidates: Vec<String> = snapshot["seats"].as_object().into_iter().flat_map(|m| m.iter())
                .filter(|(_, s)| s["running"].as_u64() == Some(0) && !truthy(&s["parked"]) && s.get("program_alive") != Some(&Value::Bool(false)))
                .map(|(n, _)| n.clone()).collect();
            candidates.sort();
            if !candidates.is_empty() {
                let seat = {
                    let mut hold = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
                    let next = candidates.iter().find(|n| hold.cursor.as_ref().is_none_or(|c| n.as_str() > c.as_str())).unwrap_or(&candidates[0]).clone();
                    hold.cursor = Some(next.clone());
                    next
                };
                refilled = self.refill_on(&seat, &snapshot, false, None);
                picked = Some(seat);
            }
        }
        self.refresh_hold_fp();
        json!({"state": snapshot["state"], "seat": picked, "refill": refilled})
    }

    pub fn digest(&self, limit: usize) -> Value {
        self.actuator.digest(limit)
    }

    pub fn pull(&self, project: Option<&str>, limit: Option<usize>) -> Value {
        let st = match Settings::load(&self.estate.root) {
            Ok(st) => st,
            Err(e) => {
                return json!({"state": "UNKNOWN", "why": format!("task settings unread: {e}"), "items": Value::Null})
            }
        };
        let view = match self.estate.task_view(&st) {
            Ok(view) => view,
            Err(why) => {
                return json!({"state": "UNKNOWN", "why": why, "items": Value::Null})
            }
        };
        let mut items: Vec<Value> = Vec::new();
        for (rid, row) in view.iter() {
            if row.get("status").and_then(Value::as_str) != Some("open") {
                continue;
            }
            if let Some(project) = project {
                if row.get("project").and_then(Value::as_str) != Some(project) {
                    continue;
                }
            }
            let mut item = (**row).clone();
            item.insert("id".into(), Value::String(rid.clone()));
            items.push(Value::Object(item));
        }
        let items = ordered(board_order(items, &st), &st);
        let items = match limit {
            Some(limit) => items.into_iter().take(limit).collect(),
            None => items,
        };
        json!({"state": "ok", "items": items})
    }

    pub fn refill(&self, seat: &str, approve: bool, actor: Option<&str>) -> Value {
        if approve {
            let state = self.snap();
            return self.refill_on(seat, &state, true, actor);
        }
        let state = self.held_or_snap(clock::now());
        let got = self.refill_on(seat, &state, false, actor);
        self.refresh_hold_fp();
        got
    }

    fn refill_on(&self, seat: &str, state: &Value, approve: bool, actor: Option<&str>) -> Value {
        if state["state"].as_str() != Some("OK") {
            return state.clone();
        }
        let Some(target) = state["seats"].get(seat) else {
            return json!({"state": "UNKNOWN", "why": "seat absent from custody reading"});
        };
        let live = match self.actuator.live() {
            Ok(live) => live,
            Err(e) => {
                return json!({"state": "UNKNOWN", "why": format!("custody settings unread: {e}")})
            }
        };
        let st = match self.task_settings() {
            Ok(st) => st,
            Err(e) => {
                return json!({"state": "UNKNOWN", "why": format!("task settings unread: {e}")})
            }
        };
        let candidates: Vec<&Value> = state["rows"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .filter(|row| {
                // Open as a seat may start it (record::work_status): a native clock is no seat at work.
                !truthy(&row["owner"])
                    && row.as_object().and_then(crate::record::work_status) == Some("open")
                    && crate::actuator::serves_of(target, row, &live.any_project)
            })
            .collect();
        let rows = ordered_refs(candidates, &st);
        let mut reasons: Vec<Value> = Vec::new();
        for row in rows {
            if truthy(&row["owner"])
                || row.as_object().and_then(crate::record::work_status) != Some("open")
                || !crate::actuator::serves_of(target, row, &live.any_project)
            {
                continue;
            }
            let advice = self.actuator.advise_doc(row, target, state, false);
            if advice["state"].as_str() == Some("OK") {
                let row_rev = row["rev"].as_u64().unwrap_or(0);
                let seat_rev = target["rev"].as_u64().unwrap_or(0);
                let policy_rev = state["policy_rev"].as_u64().unwrap_or(0);
                return self.actuator.claim(
                    row["id"].as_str().unwrap_or(""),
                    seat,
                    row_rev,
                    seat_rev,
                    policy_rev,
                    approve,
                    Actuator::claim_policy(state, row, target),
                    actor,
                );
            }
            reasons.push(advice);
        }
        let any_unknown = reasons
            .iter()
            .any(|r| r["state"].as_str() == Some("UNKNOWN"));
        let why = reasons
            .iter()
            .filter_map(|r| r["why"].as_str())
            .collect::<Vec<_>>()
            .join("; ");
        json!({
            "state": if any_unknown { "UNKNOWN" } else { "ok" },
            "why": if why.is_empty() { "no eligible queued work".to_owned() } else { why },
            "items": [],
        })
    }

    pub fn wall_handoff(&self, seat: &str, approve: bool, actor: Option<&str>) -> Value {
        let snap = self.snap();
        if snap["state"].as_str() != Some("OK") {
            return snap;
        }
        let Some(source) = snap["seats"].get(seat).cloned() else {
            return json!({"state": "UNKNOWN", "why": "source seat unread"});
        };
        let mut revs: BTreeMap<(String, String), u64> = BTreeMap::new();
        let blocked = truthy(&source["native_claims"]);
        let parked = source["parked"] == Value::Bool(true);
        let requests_zero = source["requests"].as_u64() == Some(0);
        let running_zero = source["running"].as_u64() == Some(0);
        if !blocked && !(parked && requests_zero && running_zero) {
            let seat_rev = source["rev"].as_u64().unwrap_or(0);
            let got = self.actuator.park(seat, seat_rev, approve);
            if got["state"].as_str() == Some("acted") {
                if let Some(rid) = got["receipt_id"].as_str() {
                    carry_versions(&self.actuator, rid, &mut revs);
                }
            }
            return got;
        }
        let mut candidates: Vec<Value> = snap["seats"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .filter(|s| s["name"].as_str() != Some(seat))
            .cloned()
            .collect();
        candidates.sort_by(|a, b| {
            let load = |s: &Value| {
                let running = s["running"].as_f64().unwrap_or(0.0);
                let width = crate::actuator::width_of(s)
                    .map(|w| w as f64)
                    .unwrap_or(1.0);
                (running / width, s["name"].as_str().unwrap_or("").to_owned())
            };
            load(a).partial_cmp(&load(b)).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut moves: Vec<Value> = Vec::new();
        let active: Vec<Value> = snap["active"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for lease in active {
            if lease["seat"].as_str() != Some(seat) {
                continue;
            }
            let row_id = lease["row_id"].as_str().unwrap_or("");
            let Some(row) = snap["rows"].get(row_id).cloned() else {
                moves.push(json!({"state": "UNKNOWN", "why": "held row unread"}));
                continue;
            };
            let mut moved = false;
            for target in &candidates {
                let advice = self.actuator.advise_doc(&row, target, &snap, true);
                if advice["state"].as_str() != Some("OK") {
                    continue;
                }
                let target_name = target["name"].as_str().unwrap_or("");
                let row_rev = revs
                    .get(&("row".to_owned(), row["id"].as_str().unwrap_or("").to_owned()))
                    .copied()
                    .or_else(|| row["rev"].as_u64())
                    .unwrap_or(0);
                let source_rev = revs
                    .get(&("seat".to_owned(), seat.to_owned()))
                    .copied()
                    .or_else(|| source["rev"].as_u64())
                    .unwrap_or(0);
                let target_rev = revs
                    .get(&("seat".to_owned(), target_name.to_owned()))
                    .copied()
                    .or_else(|| target["rev"].as_u64())
                    .unwrap_or(0);
                let policy_rev = snap["policy_rev"].as_u64().unwrap_or(0);
                let got = self.actuator.handoff(
                    row["id"].as_str().unwrap_or(""),
                    seat,
                    target_name,
                    row_rev,
                    source_rev,
                    target_rev,
                    policy_rev,
                    approve && !blocked,
                    blocked,
                    Actuator::claim_policy(&snap, &row, target),
                    actor,
                );
                if got["state"].as_str() == Some("acted") {
                    if let Some(rid) = got["receipt_id"].as_str() {
                        carry_versions(&self.actuator, rid, &mut revs);
                    }
                }
                moves.push(got);
                moved = true;
                break;
            }
            if !moved {
                moves.push(json!({
                    "state": "UNKNOWN",
                    "why": "no eligible same-project seat with measured headroom",
                    "row_id": row["id"].clone(),
                }));
            }
        }
        json!({
            "state": if blocked && !moves.is_empty() { "proposed" } else { "ok" },
            "items": moves,
            "why": if blocked { source["handoff_blocker"].clone() } else { Value::Null },
        })
    }

    fn redate_snap_in_place(out: &mut Value, now: f64) {
        if let Value::Object(m) = out {
            m.insert("at".into(), Value::from(now));
            m.insert("valid_until".into(), Value::from(now + 30.0));
            if let Some(Value::Array(pools)) = m.get_mut("pools") {
                for pool in pools.iter_mut() {
                    if let Value::Object(pm) = pool {
                        pm.insert("valid_until".into(), Value::from(now + 30.0));
                    }
                }
            }
        }
    }

    pub fn status(&self, seat: &str, limit: Option<u64>) -> Value {
        self.actuator.status(seat, limit)
    }

    pub fn advise(&self, seat: &str, row_id: &str) -> Value {
        let snap = self.snap();
        let row = snap["rows"].get(row_id).cloned().unwrap_or(Value::Null);
        let seat = snap["seats"].get(seat).cloned().unwrap_or(Value::Null);
        self.actuator.advise_doc(&row, &seat, &snap, false)
    }
}

fn carry_versions(actuator: &Actuator, receipt_id: &str, revs: &mut BTreeMap<(String, String), u64>) {
    let Some(versions) = actuator.versions(receipt_id) else {
        return;
    };
    if let Value::Object(kinds) = versions {
        for (kind, entries) in kinds {
            if let Value::Object(entries) = entries {
                for (ident, rev) in entries {
                    if let Some(rev) = rev.as_u64() {
                        revs.insert((kind.clone(), ident.clone()), rev);
                    }
                }
            }
        }
    }
}

// -- the reading ----------------------------------------------------------------------------------------------------

/// The flat settings document (`<root>/settings.json`), for the policy keys and memo/pool bounds the typed
/// `Settings` does not carry. `home.setting`'s source for those; absent reads Null (the catalog default is the
/// same "no override" answer for the revision's purposes — it moves when the standing value does).
fn settings_doc(root: &Path) -> Result<Map<String, Value>, String> {
    let path = root.join("settings.json");
    // A failed or partial read is not evidence that the default rest directory is in use.
    match fleetd_infra::fs::read_no_follow(&path, 16 * 1024 * 1024, false) {
        Ok((_, true)) => Err("custody settings.json exceeds the reading bound".into()),
        Ok((bytes, false)) => json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// One dotted settings key's value: the typed `Settings` field where this build carries it (its catalog default
/// included), else the flat document's, else Null.
fn setting_value(st: &Settings, doc: &Map<String, Value>, key: &str) -> Value {
    let typed = match key {
        "actuators.enabled" => Some(Value::Bool(st.actuators_enabled)),
        "capacity.provider_families" => Some(Value::Array(
            st.capacity_provider_families
                .iter()
                .map(|w| Value::String(w.clone()))
                .collect(),
        )),
        "custody.headroom_floor_pct" => Some(Value::from(st.custody_headroom_floor_pct)),
        "custody.any_project_seats" => Some(Value::Array(
            st.custody_any_project_seats
                .iter()
                .map(|s| Value::String(s.clone()))
                .collect(),
        )),
        _ => None,
    };
    typed
        .or_else(|| doc.get(key).cloned())
        .unwrap_or(Value::Null)
}

/// Zero-clone `Serialize` adapter emitting a `Value` with recursively sorted object keys.
struct SortedValue<'a>(&'a Value);

impl Serialize for SortedValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(map) => SortedMap(map).serialize(serializer),
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&SortedValue(item))?;
                }
                seq.end()
            }
            other => other.serialize(serializer),
        }
    }
}

/// Zero-clone `Serialize` adapter emitting a `Map` with keys in lexicographical order.
struct SortedMap<'a>(&'a Map<String, Value>);

impl Serialize for SortedMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut prev: Option<&str> = None;
        let mut sorted = true;
        for k in self.0.keys() {
            if prev.is_some_and(|p| p > k.as_str()) {
                sorted = false;
                break;
            }
            prev = Some(k.as_str());
        }
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        if sorted {
            for (k, v) in self.0 {
                map.serialize_entry(k, &SortedValue(v))?;
            }
        } else {
            let mut entries: Vec<(&String, &Value)> = self.0.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in entries {
                map.serialize_entry(k, &SortedValue(v))?;
            }
        }
        map.end()
    }
}

fn revision_map_with_buf(map: &Map<String, Value>, buf: &mut Vec<u8>) -> Value {
    buf.clear();
    if serde_json::to_writer(&mut *buf, &SortedMap(map)).is_err() {
        buf.clear();
    }
    let hex = fleetd_infra::crypto::sha256_hex(buf);
    let head = &hex[..16.min(hex.len())];
    Value::from(u64::from_str_radix(head, 16).unwrap_or(0))
}

fn revision(value: &Value) -> Value {
    let mut buf = Vec::new();
    if serde_json::to_writer(&mut buf, &SortedValue(value)).is_err() {
        buf.clear();
    }
    let hex = fleetd_infra::crypto::sha256_hex(&buf);
    let head = &hex[..16.min(hex.len())];
    Value::from(u64::from_str_radix(head, 16).unwrap_or(0))
}

#[cfg(test)]
thread_local! {
    static ROW_REVS_HASHED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SNAP_CLONES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn row_revs_hashed() -> u64 {
    ROW_REVS_HASHED.with(std::cell::Cell::get)
}

#[cfg(test)]
fn snap_clones() -> u64 {
    SNAP_CLONES.with(std::cell::Cell::get)
}

fn origin_of(row: &Value) -> Option<&str> {
    row.get("origin")
        .and_then(Value::as_str)
        .filter(|o| *o == "owner" || *o == "agent")
}

pub fn filed_epoch(row: &Value) -> Option<f64> {
    archive::stamp(row.get("ts"))
}

/// A board row's sort key: (rank, tax slot, filed flag+epoch, sort key).
type BoardKey = (i64, (u8, f64), (u8, f64), (u8, String, u64, String));

fn board_key(row: &Value, st: &Settings) -> BoardKey {
    let empty;
    let map = match row.as_object() {
        Some(m) => m,
        None => {
            empty = Map::new();
            &empty
        }
    };
    let (rank, sort) = record::rank_key(map, &st.priorities, &st.rank);
    let filed = filed_epoch(row);
    let filed_part = match filed {
        Some(at) => (0u8, at),
        None => (1u8, 0.0),
    };
    (rank, (1u8, 0.0), filed_part, sort)
}

fn board_order(rows: Vec<Value>, st: &Settings) -> Vec<Value> {
    let mut keyed: Vec<(BoardOrd, usize, Value)> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| (board_key(&r, st), i, r))
        .collect();
    keyed.sort_by(|a, b| board_cmp(&a.0, &b.0).then(a.1.cmp(&b.1)));
    keyed.into_iter().map(|(_, _, r)| r).collect()
}

type BoardOrd = (i64, (u8, f64), (u8, f64), (u8, String, u64, String));

/// The board key's order: f64 has no `Ord`, so the epochs compare with `partial_cmp` (equal on NaN — a NaN epoch
/// sorts with its peers rather than panicking, matching Python's total order on the same values).
fn board_cmp(a: &BoardOrd, b: &BoardOrd) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let epoch = |x: f64, y: f64| x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    a.0.cmp(&b.0)
        .then(a.1.0.cmp(&b.1.0))
        .then(epoch(a.1.1, b.1.1))
        .then(a.2.0.cmp(&b.2.0))
        .then(epoch(a.2.1, b.2.1))
        .then(a.3.cmp(&b.3))
}

fn ordered(rows: Vec<Value>, st: &Settings) -> Vec<Value> {
    let mut keyed: Vec<((i64, bool), usize, Value)> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let rank = match r.as_object() {
                Some(map) => record::rank_key(map, &st.priorities, &st.rank).0,
                None => record::rank_key(&Map::new(), &st.priorities, &st.rank).0,
            };
            let not_owner = st.owner_first && origin_of(&r) != Some("owner");
            ((rank, not_owner), i, r)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    keyed.into_iter().map(|(_, _, r)| r).collect()
}

/// Zero-clone equivalent of `ordered(board_order(rows, st), st)` over borrowed row references for `refill_on`:
/// identical rank -> owner_first -> board_key -> original-index order without cloning multi-KiB row bodies.
fn ordered_refs<'a>(rows: Vec<&'a Value>, st: &Settings) -> Vec<&'a Value> {
    let mut keyed: Vec<(bool, BoardOrd, usize, &'a Value)> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let not_owner = st.owner_first && origin_of(r) != Some("owner");
            (not_owner, board_key(r, st), i, r)
        })
        .collect();
    keyed.sort_by(|a, b| {
        a.1 .0
            .cmp(&b.1 .0)
            .then(a.0.cmp(&b.0))
            .then_with(|| board_cmp(&a.1, &b.1))
            .then(a.2.cmp(&b.2))
    });
    keyed.into_iter().map(|(_, _, _, r)| r).collect()
}

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);
type StampedEntry<T> = (PathBuf, FileStamp, std::sync::Arc<T>);

fn settled_regular_stamp(path: &Path) -> Option<(FileStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {
            let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
            let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
            let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
            Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
        }
        _ => None,
    }
}

struct ProjectEntry {
    retired: bool,
    successor: Option<String>,
    aliases: Vec<String>,
    path: Option<String>,
    cwd_prefixes: Vec<String>,
}

struct ProjectIndex {
    entries: BTreeMap<String, ProjectEntry>,
    aliases: BTreeMap<String, Option<String>>,
    basenames: BTreeMap<String, Option<String>>,
    prefixes: Vec<(String, u8, String)>,
}

fn parse_project_entry(rec: &Value) -> ProjectEntry {
    let retired = rec.get("retired").is_some_and(truthy);
    let successor = rec
        .get("successor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let aliases = rec
        .get("aliases")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let path = rec
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| p.starts_with('/'))
        .map(str::to_owned);
    let cwd_prefixes = rec
        .get("cv_scope")
        .and_then(|s| s.get("cwd_prefixes"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|p| p.starts_with('/'))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    ProjectEntry { retired, successor, aliases, path, cwd_prefixes }
}

fn follow_successor(entries: &BTreeMap<String, ProjectEntry>, start: &str) -> Option<String> {
    let mut cur = start;
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(cur);
    while let Some(next) = entries.get(cur).and_then(|e| e.successor.as_deref()) {
        if !entries.contains_key(next) {
            break;
        }
        if !seen.insert(next) {
            return None;
        }
        cur = next;
    }
    Some(cur.to_owned())
}

fn insert_unique_target(map: &mut BTreeMap<String, Option<String>>, key: String, target: &str) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, Some(target.to_owned()));
        }
        Some(slot) if slot.as_deref() != Some(target) => {
            *slot = None;
        }
        Some(_) => {}
    }
}

impl ProjectIndex {
    fn build(entries: BTreeMap<String, ProjectEntry>) -> ProjectIndex {
        let mut aliases: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut basenames: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut prefixes: Vec<(String, u8, String)> = Vec::new();
        for (key, entry) in &entries {
            if entry.retired {
                continue;
            }
            let Some(target) = follow_successor(&entries, key) else {
                continue;
            };
            for alias in &entry.aliases {
                insert_unique_target(&mut aliases, alias.clone(), &target);
            }
            if let Some(path) = &entry.path {
                let trimmed = path.trim_end_matches('/');
                if let Some(base) = Path::new(trimmed)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|b| !b.is_empty())
                {
                    insert_unique_target(&mut basenames, base.to_owned(), &target);
                }
                if !trimmed.is_empty() {
                    prefixes.push((trimmed.to_owned(), 2, target.clone()));
                    prefixes.push((format!("{trimmed}-wt"), 0, target.clone()));
                }
            }
            for prefix in &entry.cwd_prefixes {
                let trimmed = prefix.trim_end_matches('/');
                if !trimmed.is_empty() {
                    prefixes.push((trimmed.to_owned(), 1, target.clone()));
                    prefixes.push((format!("{trimmed}-wt"), 0, target.clone()));
                }
            }
        }
        prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(b.1.cmp(&a.1)));
        ProjectIndex { entries, aliases, basenames, prefixes }
    }

    fn resolve(&self, label: &str) -> Option<String> {
        if label.starts_with('/') {
            let trimmed = label.trim_end_matches('/');
            let norm = if trimmed.is_empty() { "/" } else { trimmed };
            let mut best: Option<(usize, u8, &str)> = None;
            for (prefix, rank, target) in &self.prefixes {
                let matched = norm == prefix.as_str()
                    || norm
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'));
                if !matched {
                    continue;
                }
                match best {
                    None => best = Some((prefix.len(), *rank, target.as_str())),
                    Some((blen, brank, btgt)) if (prefix.len(), *rank) == (blen, brank) && btgt != target.as_str() => {
                        return None;
                    }
                    Some((blen, brank, _)) if (prefix.len(), *rank) == (blen, brank) => {}
                    Some(_) => break,
                }
            }
            return best.map(|(_, _, t)| t.to_owned());
        }
        if self.entries.get(label).is_some_and(|e| !e.retired || e.successor.is_some()) {
            return follow_successor(&self.entries, label);
        }
        if let Some(slot) = self.aliases.get(label) {
            return slot.clone();
        }
        if self.entries.contains_key(label) {
            return Some(label.to_owned());
        }
        if let Some(slot) = self.basenames.get(label) {
            return slot.clone();
        }
        let mut active_best: Option<(usize, Option<String>)> = None;
        let mut retired_best: Option<(usize, Option<String>)> = None;
        let consider = |slot: &mut Option<(usize, Option<String>)>, prefix: &str, target: Option<String>| {
            if !label.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('-')) {
                return;
            }
            let len = prefix.len();
            match slot {
                None => *slot = Some((len, target)),
                Some((best_len, _)) if len > *best_len => *slot = Some((len, target)),
                Some((best_len, best_tgt)) if len == *best_len && *best_tgt != target => {
                    *best_tgt = None;
                }
                Some(_) => {}
            }
        };
        for (key, entry) in &self.entries {
            if !entry.retired || entry.successor.is_some() {
                consider(&mut active_best, key, follow_successor(&self.entries, key));
            } else {
                consider(&mut retired_best, key, Some(key.clone()));
            }
        }
        for (alias, target) in &self.aliases {
            consider(&mut active_best, alias, target.clone());
        }
        for (base, target) in &self.basenames {
            consider(&mut active_best, base, target.clone());
        }
        if let Some((_, target)) = active_best {
            return target;
        }
        retired_best.and_then(|(_, target)| target)
    }
}

fn load_project_index(registry: &Path, authored: Option<&Path>) -> Option<ProjectIndex> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(registry, 16 * 1024 * 1024, false).ok()?;
    let doc = json::decode::<Value>(&bytes).ok()?;
    let mut entries: BTreeMap<String, ProjectEntry> = BTreeMap::new();
    if let Some(projects) = doc["projects"].as_object() {
        for (key, rec) in projects {
            entries.insert(key.clone(), parse_project_entry(rec));
        }
    }
    if let Some(projects) = authored
        .and_then(|p| fleetd_infra::fs::read_no_follow(p, 16 * 1024 * 1024, false).ok())
        .and_then(|(b, _)| json::decode::<Value>(&b).ok())
        .and_then(|d| d.get("projects").and_then(Value::as_object).cloned())
    {
        for (key, rec) in &projects {
            let parsed = parse_project_entry(rec);
            if let Some(existing) = entries.get_mut(key) {
                if parsed.retired {
                    existing.retired = true;
                }
                if existing.successor.is_none() {
                    existing.successor = parsed.successor;
                }
                for alias in parsed.aliases {
                    if !existing.aliases.contains(&alias) {
                        existing.aliases.push(alias);
                    }
                }
                if existing.path.is_none() {
                    existing.path = parsed.path;
                }
            } else if parsed.retired && parsed.successor.is_some() {
                entries.insert(key.clone(), parsed);
            }
        }
    }
    Some(ProjectIndex::build(entries))
}

type ProjectCacheEntry = (PathBuf, FileStamp, Option<FileStamp>, std::sync::Arc<ProjectIndex>);

/// Whether `<root>/registry.json` (or the shared regular file it links to) is present.
pub(crate) fn has_registry(root: &Path) -> bool {
    fleetd_infra::fs::shared_target(&root.join("registry.json"))
        .ok()
        .is_some_and(|p| std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()))
}

/// Resolve a project label, alias, retired successor, checkout path/worktree, or unique checkout directory basename to its canonical registered project id over `<root>/registry.json` (plus sibling `registry-authored.json` when present).
pub fn project_key(root: &Path, label: Option<&str>) -> Option<String> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<ProjectCacheEntry>>> =
        std::sync::OnceLock::new();
    let label = label?.trim();
    if label.is_empty() {
        return None;
    }
    let Ok(registry) = fleetd_infra::fs::shared_target(&root.join("registry.json")) else {
        return None;
    };
    let authored = registry
        .parent()
        .map(|dir| dir.join("registry-authored.json"))
        .and_then(|p| fleetd_infra::fs::shared_target(&p).ok());
    let reg_stat = settled_regular_stamp(&registry);
    let auth_stat = match authored.as_deref() {
        None => Some((None, true)),
        Some(p) => match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((None, true)),
            _ => settled_regular_stamp(p).map(|(s, settled)| (Some(s), settled)),
        },
    };
    let cache = CACHE.get_or_init(Default::default);
    let cached = if let (Some((r_stamp, true)), Some((a_stamp, true))) = (reg_stat, auth_stat) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held
            .iter()
            .position(|(p, rs, as_, _)| p == &registry && *rs == r_stamp && *as_ == a_stamp)
        {
            let v = std::sync::Arc::clone(&held[pos].3);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            Some(v)
        } else {
            None
        }
    } else {
        None
    };
    let index = match cached {
        Some(v) => v,
        None => {
            let parsed = std::sync::Arc::new(load_project_index(&registry, authored.as_deref())?);
            if let (Some((r_stamp, true)), Some((a_stamp, true))) = (reg_stat, auth_stat) {
                let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                held.retain(|(p, _, _, _)| p != &registry);
                while held.len() >= 16 {
                    held.remove(0);
                }
                held.push((registry, r_stamp, a_stamp, std::sync::Arc::clone(&parsed)));
            }
            parsed
        }
    };
    index.resolve(label)
}

pub fn slots_memo(
    root: &Path,
    seat: &str,
    now: f64,
    memo_s: f64,
) -> (Option<Value>, Option<String>, &'static str) {
    let (doc, at) = match named_slots_memo(root, seat) {
        Ok(read) => read,
        Err((why, state)) => return (None, Some(why), state),
    };
    match at {
        Some(at) if at >= 0.0 && now - at >= 0.0 && now - at < memo_s => (Some((*doc).clone()), None, "fresh"),
        _ => (
            None,
            Some(format!("the resident slots memo for {seat} is stale")),
            "stale",
        ),
    }
}

/// When the seat's slots memo was last stamped, fresh or not: the last moment the resident counted a live harness of the
/// seat (fleetd-planner seatlive.rs drops a seat whose harness is gone, so its memo stops moving). None: no memo, one that
/// does not read, names another seat or is not v1, so the moment is UNKNOWN.
pub fn slots_memo_at(root: &Path, seat: &str) -> Option<f64> {
    named_slots_memo(root, seat).ok().and_then(|(_, at)| at).filter(|at| at.is_finite() && *at >= 0.0)
}

/// A slots memo doc that names its seat, with its `at` when the doc is v1.
type NamedMemo = (std::sync::Arc<Value>, Option<f64>);

/// The seat's slots memo doc when it reads as an object naming this seat, with its `at` when the doc is v1; Err: why it
/// did not, and the memo state word (`missing` or `other`).
fn named_slots_memo(root: &Path, seat: &str) -> Result<NamedMemo, (String, &'static str)> {
    if seat.is_empty() || seat == "." || seat == ".." || seat.contains(['/', '\\', '\0']) {
        return Err((format!("the resident slots memo for {seat} did not read"), "other"));
    }
    const SLOTS_MEMO_CACHE_CAP: usize = 512;
    type SlotsMemoCache = std::collections::HashMap<PathBuf, (FileStamp, std::sync::Arc<Value>)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<SlotsMemoCache>> =
        std::sync::OnceLock::new();
    let path = root
        .join(".state")
        .join(format!("stopguard-slots-{seat}.json"));
    let before = settled_regular_stamp(&path);
    let cache = CACHE.get_or_init(Default::default);
    let doc: Option<std::sync::Arc<Value>> = if let Some((stamp, true)) = before {
        let held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.get(&path).and_then(|(s, v)| (*s == stamp).then(|| std::sync::Arc::clone(v)))
    } else {
        None
    };
    let doc: Option<std::sync::Arc<Value>> = match doc {
        Some(v) => Some(v),
        None => {
            let parsed: Option<Value> = fleetd_infra::fs::read_no_follow(&path, 65536, false)
                .ok()
                .and_then(|(bytes, _)| json::decode(&bytes).ok())
                .filter(|d: &Value| d.is_object());
            match parsed {
                Some(d) => {
                    let arc = std::sync::Arc::new(d);
                    if let Some((stamp, true)) = before {
                        if settled_regular_stamp(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                            if held.len() >= SLOTS_MEMO_CACHE_CAP && !held.contains_key(&path) {
                                held.clear();
                            }
                            held.insert(path.clone(), (stamp, std::sync::Arc::clone(&arc)));
                        } else {
                            cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                        }
                    } else {
                        cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                    }
                    Some(arc)
                }
                None => {
                    cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                    None
                }
            }
        }
    };
    let Some(doc) = doc else {
        return Err(if std::fs::symlink_metadata(&path).is_ok() {
            (format!("the resident slots memo for {seat} did not read"), "other")
        } else {
            (format!("no resident slots memo for {seat}"), "missing")
        });
    };
    if !doc["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat)) {
        return Err((format!("the resident slots memo for {seat} names another seat"), "other"));
    }
    let at = if fleetd_infra::json::py_eq_int(doc.get("v"), SLOTS_MEMO_VERSION as i64) {
        doc["at"].as_f64()
    } else {
        None
    };
    Ok((doc, at))
}

pub fn pools_reading(root: &Path, now: f64, snapshot_name: &str) -> (Vec<Value>, Option<String>) {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<StampedEntry<Value>>>> =
        std::sync::OnceLock::new();
    if snapshot_name.is_empty()
        || snapshot_name == "."
        || snapshot_name == ".."
        || snapshot_name.contains(['/', '\\', '\0'])
    {
        return (
            Vec::new(),
            Some(format!("invalid pool snapshot name: {snapshot_name}")),
        );
    }
    let path = root.join(".state").join(snapshot_name);
    let stat = settled_regular_stamp(&path);
    let cache = CACHE.get_or_init(Default::default);
    let cached = if let Some((stamp, true)) = stat {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let v = std::sync::Arc::clone(&held[pos].2);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            Some(v)
        } else {
            None
        }
    } else {
        None
    };
    let doc: std::sync::Arc<Value> = match cached {
        Some(v) => v,
        None => match fleetd_infra::fs::read_no_follow(&path, 16 * 1024 * 1024, false) {
            Ok((bytes, _)) => match json::decode::<Value>(&bytes) {
                Ok(doc) => {
                    let doc = std::sync::Arc::new(doc);
                    if let Some((stamp, true)) = stat {
                        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                        held.retain(|(p, _, _)| p != &path);
                        while held.len() >= 16 {
                            held.remove(0);
                        }
                        held.push((path.clone(), stamp, std::sync::Arc::clone(&doc)));
                    }
                    doc
                }
                Err(_) => {
                    return (
                        Vec::new(),
                        Some(if std::fs::symlink_metadata(&path).is_ok() {
                            "common cache unreadable/malformed".to_owned()
                        } else {
                            "common cache absent".to_owned()
                        }),
                    )
                }
            },
            Err(_) => {
                return (
                    Vec::new(),
                    Some(if std::fs::symlink_metadata(&path).is_ok() {
                        "common cache unreadable/malformed".to_owned()
                    } else {
                        "common cache absent".to_owned()
                    }),
                )
            }
        },
    };
    let ts = doc["ts"].as_f64();
    let fresh = doc["fresh_until"].as_f64();
    let stale = match (ts, fresh) {
        (Some(_), Some(f)) if now <= f => None,
        (Some(t), _) => Some(format!(
            "the capacity record is {}s old, past its fresh_until",
            (now - t).max(0.0)
        )),
        _ => Some("the capacity record names no ts or fresh_until".to_owned()),
    };
    if let Some(why) = stale {
        return (Vec::new(), Some(why));
    }
    let until = fresh.unwrap_or(now);
    let pools: Vec<Value> = doc["pools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|p| p.is_object())
                .map(|p| {
                    let mut row = p.clone();
                    if let Value::Object(m) = &mut row {
                        m.insert("valid_until".into(), Value::from(until));
                    }
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    (pools, None)
}

fn execution_fence(rows: &Value) -> Value {
    match rows {
        Value::Null => Value::Null,
        Value::Array(list) => Value::Array(
            list.iter()
                .map(|row| {
                    if !row.is_object() {
                        return row.clone();
                    }
                    let mut out = Map::new();
                    for key in ["agent", "row", "lane", "running"] {
                        if let Some(v) = row.get(key) {
                            out.insert(key.to_owned(), v.clone());
                        }
                    }
                    if let Some(shells) = row.get("shells").and_then(Value::as_array) {
                        out.insert(
                            "shells".into(),
                            Value::Array(
                                shells
                                    .iter()
                                    .map(|shell| {
                                        let mut s = shell.clone();
                                        if let Value::Object(m) = &mut s {
                                            m.remove("age_s");
                                        }
                                        s
                                    })
                                    .collect(),
                            ),
                        );
                    }
                    Value::Object(out)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn declared_width(
    doc: &Map<String, Value>,
    memo: Option<&Value>,
    family: Option<&str>,
) -> (Option<u64>, Option<String>) {
    if let Some(w) = memo
        .and_then(|m| m["effective"].as_u64())
        .filter(|w| *w > 0)
    {
        return (Some(w), None);
    }
    if let Some(w) = family.and_then(|f| WIDTHS.iter().find(|(k, _)| *k == f).map(|(_, w)| *w)) {
        return (Some(w), None);
    }
    if let Some(w) = doc
        .get("subagent_cap.default")
        .and_then(Value::as_u64)
        .filter(|w| *w > 0)
    {
        return (Some(w), None);
    }
    (
        None,
        Some("declared width unread: no memo effective, family width or subagent_cap.default".to_owned()),
    )
}

#[allow(clippy::too_many_arguments)]
fn seat_reading(
    estate: &Estate,
    rest_dir: &Path,
    doc: &Map<String, Value>,
    register: &Register,
    name: &str,
    record: &Value,
    finished: &BTreeMap<String, Vec<String>>,
    now: f64,
) -> Result<Value, String> {
    let root = &estate.root;
    let memo_s = doc
        .get("stopguard.slots_memo_s")
        .and_then(Value::as_f64)
        .unwrap_or(300.0);
    let (memo, memo_why, _state) = slots_memo(root, name, now, memo_s);
    let rest: lifecycle::RestReading = fleetd_seats::wake::read::rest_record_in(rest_dir, name).into();
    let held = rest.standing(now).cloned();
    let rest_why = match &rest {
        lifecycle::RestReading::Unreadable(why) => Some(why.clone()),
        _ => None,
    };
    // An unreadable or mismatched wall_park custody record holds THIS seat (parked=true, walled=false)
    // just as an unreadable rest record does, rather than aborting the entire fleet's custody census.
    let (episode_parked, episode_why) = match lifecycle::episode(record) {
        Ok(ep) => (
            ep.as_ref()
                .is_some_and(|e| !lifecycle::PARK_TERMINAL.contains(&e.phase.as_str())),
            None,
        ),
        Err(why) => (false, Some(why)),
    };
    let seat_record = register
        .get(name)
        .map_err(|e| format!("seat record unread: {name} ({e})"))?
        .ok_or_else(|| format!("seat record unread: {name}"))?;
    let resting = held.is_some() || lifecycle::down_of(&seat_record).is_some();
    let label = memo
        .as_ref()
        .and_then(|m| m["project"].as_str())
        .or_else(|| record.get("room").and_then(Value::as_str));
    let project = project_key(root, label);
    let family = memo
        .as_ref()
        .and_then(|m| m["family"].as_str())
        .or_else(|| record.get("family").and_then(Value::as_str));
    let execution_rows = Value::Null;
    let execution_why = "no lane custody ledger is bound here";
    let execution_fence = execution_fence(&execution_rows);
    // No lane-end reader and no process census are bound: running_rows stays empty, program_alive absent.
    let lanes_why = "no lane-end reader is bound here";
    let (width, width_why) = declared_width(doc, memo.as_ref(), family);
    let mut why = rest_why
        .clone()
        .or_else(|| episode_why.clone())
        .or(memo_why);
    if why.is_none() {
        why = width_why.clone();
    }
    let mut seat = Map::new();
    seat.insert("name".into(), Value::String(name.to_owned()));
    seat.insert(
        "project".into(),
        project.map(Value::String).unwrap_or(Value::Null),
    );
    seat.insert(
        "family".into(),
        family.map(|f| Value::String(f.to_owned())).unwrap_or(Value::Null),
    );
    seat.insert(
        "running".into(),
        memo.as_ref()
            .map(|m| m["running"].clone())
            .unwrap_or(Value::Null),
    );
    seat.insert("width".into(), width.map(Value::from).unwrap_or(Value::Null));
    seat.insert(
        "parked".into(),
        Value::Bool(episode_parked || resting || rest_why.is_some() || episode_why.is_some()),
    );
    seat.insert("walled".into(), Value::Bool(episode_parked));
    seat.insert("running_rows".into(), json!([]));
    seat.insert("execution_rows".into(), execution_rows);
    seat.insert("execution_why".into(), Value::String(execution_why.into()));
    seat.insert("lanes_why".into(), Value::String(lanes_why.into()));
    seat.insert(
        "why".into(),
        why.map(Value::String).unwrap_or(Value::Null),
    );
    seat.insert(
        "finished_rows".into(),
        Value::Array(
            finished
                .get(name)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    seat.insert("live_at".into(), Value::from(now));
    seat.insert("native_claims".into(), Value::Null);
    seat.insert(
        "handoff_blocker".into(),
        Value::String("native claims unread".into()),
    );
    let memo_for_rev: Map<String, Value> = memo
        .as_ref()
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(k, _)| k.as_str() != "at")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let rest_json = held
        .as_ref()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let source_rev = revision(&json!({
        "record": Value::Object(record.as_object().cloned().unwrap_or_default()),
        "memo": Value::Object(memo_for_rev),
        "rest": rest_json,
        "rest_why": rest_why,
        "live_lanes": Vec::<Value>::new(),
        "execution_rows": execution_fence,
        "execution_why": execution_why,
        "native_claims": Value::Null,
        "requests": Value::Null,
        "antigravity_group": Value::Null,
        "width": seat.get("width").cloned().unwrap_or(Value::Null),
        "program_alive": Value::Null,
    }));
    seat.insert("source_rev".into(), source_rev);
    Ok(Value::Object(seat))
}

fn reading(estate: &Estate) -> Result<Value, String> {
    let st = Settings::load(&estate.root)?;
    let doc = settings_doc(&estate.root)?;
    let now = clock::now();
    let view = estate.task_view(&st)?;
    let finished = estate.finished_for(&view);
    // Validate and build seats BEFORE projecting/hashing all task rows so an unreadable seat record
    // fails fast without burning CPU hashing thousands of rows only to discard them.
    // Seats: the register's names over the live records tree (old tree read for import only).
    let register = Register::new(
        estate.domain.state_root.join("seats"),
        estate.root.join("seats"),
    )
    .with_global_dir(estate.root.clone())
    .with_chat(Some(estate.domain.chat_dir.clone()));
    let names = register
        .names()
        .map_err(|e| format!("seat register unread: {e}"))?;
    // Resolve the effective directory once: read_rest would reopen a recently changed
    // settings file for every seat. The individual rest records still need fresh reads.
    let setting = fleetd_infra::settings_until::over(&doc, lifecycle::REST_DIR_KEY, now);
    let rest_dir = lifecycle::rest_dir_at(&estate.root, setting.and_then(Value::as_str));
    let mut seats = Map::new();
    for name in names {
        let record_map = register
            .get_map(&name)
            .map_err(|e| format!("seat record unread: {name} ({e})"))?
            .ok_or_else(|| format!("seat record unread: {name}"))?;
        let record_value = Value::Object(record_map);
        let body = seat_reading(
            estate,
            &rest_dir,
            &doc,
            &register,
            &name,
            &record_value,
            &finished,
            now,
        )?;
        seats.insert(name, body);
    }
    let rows = estate.project_rows(&view);
    let snapshot_name = doc
        .get("evenpace.snapshot_name")
        .and_then(Value::as_str)
        .unwrap_or("even-pace.json")
        .to_owned();
    let (pools, pools_why) = pools_reading(&estate.root, now, &snapshot_name);
    let mut policy = Map::new();
    for key in POLICY_KEYS.iter().chain(CLAIM_KEYS.iter()) {
        policy.insert(key.to_string(), setting_value(&st, &doc, key));
    }
    let mut policy_buf = Vec::new();
    let policy_rev = revision_map_with_buf(&policy, &mut policy_buf);
    let mut out = json!({
        "complete": true,
        "at": now,
        "valid_until": now + 30.0,
        "policy_rev": policy_rev,
        "policy": Value::Object(policy),
        "rows": Value::Object(rows),
        "seats": Value::Object(seats),
        "pools": Value::Array(pools),
    });
    if let Some(why) = pools_why {
        out["pools_why"] = Value::String(why);
    }
    Ok(out)
}

// -- the effect -----------------------------------------------------------------------------------------------------

fn admit(estate: &Estate, body: &Value) -> Result<(), (String, String)> {
    let st = Settings::load(&estate.root)
        .map_err(|e| ("UNKNOWN".to_owned(), format!("custody settings unread: {e}")))?;
    if !st.actuators_enabled {
        return Err(("FAIL".to_owned(), "actuators disabled".to_owned()));
    }
    let snap = reading(estate).map_err(|e| ("UNKNOWN".to_owned(), e))?;
    let refuse = |state: &str, why: String| Err((state.to_owned(), why));
    let fence = body.get("source_fence").and_then(Value::as_object);
    let Some(fence) = fence.filter(|f| f.get("seat").is_some()) else {
        return refuse("UNKNOWN", "native source fence absent".to_owned());
    };
    for (kind, entries) in fence {
        let table_name = match kind.as_str() {
            "row" => "rows",
            "seat" => "seats",
            _ => "",
        };
        let table = if table_name.is_empty() {
            None
        } else {
            snap.get(table_name).and_then(Value::as_object)
        };
        if let Value::Object(entries) = entries {
            for (ident, rev) in entries {
                let held = table
                    .and_then(|t| t.get(ident))
                    .and_then(|row| row.get("source_rev"));
                if rev.is_null() || held != Some(rev) {
                    return refuse("FAIL", format!("native {kind} changed: {ident}"));
                }
            }
        }
    }
    if body.get("policy_rev") != snap.get("policy_rev") {
        return refuse("FAIL", "native policy changed".to_owned());
    }
    let seat_name = body["seat"].as_str().unwrap_or("");
    let seat = snap["seats"].get(seat_name).cloned().unwrap_or(Value::Null);
    if seat.is_null() {
        return refuse("UNKNOWN", format!("seat unread: {seat_name}"));
    }
    if body["operation"].as_str() == Some("wake") {
        let row_id = body["row_id"].as_str().unwrap_or("");
        let Some(row) = snap["rows"].get(row_id).cloned() else {
            return refuse("UNKNOWN", "queued task disappeared".to_owned());
        };
        let row_project = row.get("project").and_then(Value::as_str).unwrap_or("");
        let seat_project = seat.get("project").and_then(Value::as_str).unwrap_or("");
        if row_project.is_empty() || row_project != seat_project {
            return refuse("FAIL", "native project boundary changed".to_owned());
        }
        if truthy(&seat["parked"]) || truthy(&seat["walled"]) {
            return refuse("FAIL", "native seat is parked or walled".to_owned());
        }
        let running = seat.get("running").and_then(Value::as_u64);
        let width = crate::actuator::width_of(&seat);
        let (Some(running), Some(width)) = (running, width) else {
            return refuse("UNKNOWN", "native width unread".to_owned());
        };
        if running >= width {
            return refuse("FAIL", "native width exhausted".to_owned());
        }
        if let Err((state, why)) =
            crate::actuator::row_ready_state(&row, seat_name, body.get("source").is_some())
        {
            return refuse(&state, why);
        }
        let floor = body["floor"].as_f64().unwrap_or(5.0);
        let head = crate::actuator::headroom_of(
            &seat,
            &snap["pools"],
            clock::now(),
            floor,
            &st.capacity_provider_families,
        );
        if head["state"].as_str() != Some("OK") {
            let state = head["state"].as_str().unwrap_or("UNKNOWN");
            let why = head["why"]
                .as_str()
                .unwrap_or("pool headroom unread")
                .to_owned();
            return refuse(state, why);
        }
    }
    Ok(())
}

fn effect_inner(estate: &Estate, key: &str, body: &Value) -> Result<Value, String> {
    let operation = body.get("operation").and_then(Value::as_str).unwrap_or("");
    if operation == "notice" {
        let seat = body["seat"].as_str().unwrap_or("");
        let text = body["text"].as_str().unwrap_or("");
        return Ok(post_machine(
            estate,
            seat,
            "override",
            text,
            key,
            body.get("next").and_then(Value::as_str),
        )
        .map(|row| json!({"state": "OK", "notice_id": row}))
        .unwrap_or_else(|why| json!({"state": "UNKNOWN", "why": why})));
    }
    if operation == "wake" {
        let seat = body["seat"].as_str().unwrap_or("");
        let rid = body["row_id"].as_str().unwrap_or("");
        let _fence = fleetd_seats::record::enter_custody(&estate.domain.chat_dir, seat)
            .map_err(|e| format!("seat {seat} custody fence: {e}"))?;
        if let Err((state, why)) = admit(estate, body) {
            return Ok(json!({"state": state, "why": why}));
        }
        let mut text = format!(
            "[ACT] Run queued work {rid} in this project; inspect the row, claim it, and start a lane within your available width."
        );
        if let Some(prior) = body.get("prior_art").and_then(Value::as_array) {
            if !prior.is_empty() {
                let ids: Vec<String> = prior
                    .iter()
                    .filter_map(|p| p["id"].as_str().map(str::to_owned))
                    .collect();
                if !ids.is_empty() {
                    text.push_str(&format!(" Prior work: {}.", ids.join(", ")));
                }
            }
        }
        let next = format!("fleet task show {rid}");
        return Ok(post_machine(estate, seat, "queue-refill", &text, key, Some(&next))
            .map(|row| json!({"state": "OK", "wake_id": row}))
            .unwrap_or_else(|why| json!({"state": "UNKNOWN", "why": why})));
    }
    if operation == "park" {
        if let Err((state, why)) = admit(estate, body) {
            return Ok(json!({"state": state, "why": why}));
        }
        return Ok(json!({
            "state": "UNKNOWN",
            "why": "the native park owner (wall lifecycle) is not bound in this build; the act stands and delivery retries"
        }));
    }
    Ok(json!({"state": "FAIL", "why": "unsupported custody effect"}))
}

fn post_machine(
    estate: &Estate,
    seat: &str,
    subsystem: &str,
    text: &str,
    key: &str,
    next: Option<&str>,
) -> Result<String, String> {
    let store = fleetd_chat::store::ChatStore::new(&estate.domain.chat_dir, &estate.domain.state_root).with_settings_root(&estate.root);
    let room = store
        .resolve_dm_target(&fleetd_chat::store::dm_room(seat))
        .map_err(|e| e.to_string())?;
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    fleetd_chat::post::machine_row_next(&store, &room, subsystem, text, seed.as_ref(), Some(key), next)
        .map(|row| row.id.unwrap_or_else(|| key.to_owned()))
        .map_err(|e| e.to_string())
}


/// Python truthiness for the JSON values a reading carries (actuator.rs's `truthy`, kept crate-local here too).
fn parse_args(
    verb: &str,
    args: &[String],
) -> Result<(BTreeMap<String, String>, Vec<String>), String> {
    let (valued, switches): (&[&str], &[&str]) = match verb {
        "run-next" | "queue-pull" => (&["--seat", "--project", "--limit"], &["--apply", "--dry-run"]),
        "park-handoff" => (&["--seat", "--reason", "--limit"], &["--apply", "--dry-run", "--force"]),
        "advisor" => (&["--seat", "--row"], &[]),
        _ => return Err(format!("no handler for {verb}")),
    };
    let mut values = BTreeMap::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if valued.contains(&arg.as_str()) {
            if values.contains_key(arg) || i + 1 == args.len() || args[i + 1].starts_with("--") {
                return Err(format!("{arg} needs one value"));
            }
            values.insert(arg.clone(), args[i + 1].clone());
            i += 2;
        } else if arg == "--json" || arg == "--help" || arg == "-h" || switches.contains(&arg.as_str()) {
            flags.push(arg.clone());
            i += 1;
        } else {
            return Err(format!("unsupported argument {arg:?}"));
        }
    }
    Ok((values, flags))
}

fn has_flag(flags: &[String], word: &str) -> bool {
    flags.iter().any(|f| f == word)
}

fn answer(doc: &Value, flags: &[String]) -> CliAnswer {
    let state = doc["state"].as_str().unwrap_or("UNKNOWN");
    let mut good = matches!(state, "ok" | "OK" | "acted" | "proposed" | "undone");
    if let Some(delivery) = doc.get("delivery").and_then(Value::as_object) {
        if !matches!(delivery["state"].as_str(), Some("OK") | Some("ok")) {
            good = false;
        }
    }
    let text = json::encode_compact_sorted(doc).unwrap_or_default();
    if has_flag(flags, "--json") {
        return CliAnswer::out(if good { 0 } else { 1 }, vec![text]);
    }
    let mut heading = state.to_owned();
    if let Some(age) = doc["age_s"].as_f64() {
        heading.push_str(&format!(", {age} s old"));
    }
    if let Some(why) = doc["why"].as_str().filter(|w| !w.is_empty()) {
        heading.push_str(&format!(": {why}"));
    }
    CliAnswer::out(if good { 0 } else { 1 }, vec![heading, text])
}

pub fn split(words: &[String]) -> Option<(&str, &[String])> {
    let mut w = words;
    if w.len() >= 2 && w[0] == "q" && w[1] == "compat" {
        w = &w[2..];
    }
    if w.first().map(String::as_str) == Some("fleet") {
        w = &w[1..];
    }
    let (verb, args) = w.split_first()?;
    matches!(verb.as_str(), "run-next" | "queue-pull" | "park-handoff" | "advisor")
        .then_some((verb.as_str(), args))
}

pub fn writes(words: &[String]) -> bool {
    let Some((verb, args)) = split(words) else {
        return false;
    };
    let Ok((_values, flags)) = parse_args(verb, args) else {
        return false;
    };
    flags.iter().any(|f| f == "--apply")
        && !flags
            .iter()
            .any(|f| f == "--dry-run" || f == "--help" || f == "-h")
}

fn usage(spelling: &str, verb: &str) -> String {
    let (valued, switches): (&str, &str) = match verb {
        "run-next" | "queue-pull" => ("[--seat VALUE] [--project VALUE] [--limit VALUE]", "[--apply] [--dry-run]"),
        "park-handoff" => ("[--seat VALUE] [--reason VALUE] [--limit VALUE]", "[--apply] [--dry-run] [--force]"),
        "advisor" => ("[--seat VALUE] [--row VALUE]", ""),
        _ => ("", ""),
    };
    format!("usage: {spelling} {valued} {switches} [--json]")
}

pub fn dispatch(
    custody: &Custody,
    verb: &str,
    args: &[String],
    caller_seat: Option<&str>,
) -> CliAnswer {
    let spelling = format!("fleet {verb}");
    let (values, flags) = match parse_args(verb, args) {
        Ok(got) => got,
        Err(why) => {
            return CliAnswer {
                lines: Vec::new(),
                notes: vec![format!("{spelling}: {why}; use {spelling} --help")],
                rc: 2,
            }
        }
    };
    if has_flag(&flags, "--help") || has_flag(&flags, "-h") {
        return CliAnswer::out(0, vec![usage(&spelling, verb)]);
    }
    let seat = values
        .get("--seat")
        .cloned()
        .or_else(|| caller_seat.map(str::to_owned))
        .unwrap_or_default();
    let apply = has_flag(&flags, "--apply") && !has_flag(&flags, "--dry-run");
    if apply {
        let own = caller_seat.is_some_and(|caller| !seat.is_empty() && seat == caller);
        if !own {
            return answer(
                &json!({"state": "FAIL", "why": "applying to another seat requires seats.manage"}),
                &flags,
            );
        }
    }
    let doc = match verb {
        "run-next" | "queue-pull" => {
            if apply {
                if values.contains_key("--project") || values.contains_key("--limit") {
                    return CliAnswer {
                        lines: Vec::new(),
                        notes: vec![format!(
                            "{spelling}: --apply claims one row for --seat; --project/--limit are read filters"
                        )],
                        rc: 2,
                    };
                }
                if seat.is_empty() {
                    return CliAnswer {
                        lines: Vec::new(),
                        notes: vec![format!("{spelling}: --apply needs a caller seat or --seat NAME")],
                        rc: 2,
                    };
                }
                custody.refill(&seat, true, caller_seat)
            } else {
                if values.contains_key("--seat") {
                    return CliAnswer {
                        lines: Vec::new(),
                        notes: vec![format!(
                            "{spelling}: --seat is for --apply; use fleet advisor --seat NAME --row ID to preview"
                        )],
                        rc: 2,
                    };
                }
                let limit = match values.get("--limit") {
                    Some(raw) => match raw.parse::<usize>() {
                        Ok(limit) => Some(limit),
                        Err(_) => {
                            return CliAnswer {
                                lines: Vec::new(),
                                notes: vec![format!("{spelling}: --limit must be a nonnegative integer")],
                                rc: 2,
                            }
                        }
                    },
                    None => None,
                };
                custody.pull(values.get("--project").map(String::as_str), limit)
            }
        }
        "park-handoff" => {
            if has_flag(&flags, "--force") || values.contains_key("--reason") {
                return CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!(
                        "{spelling}: --force --reason TEXT needs the override door, which is not bound in this build"
                    )],
                    rc: 2,
                };
            }
            if apply && values.contains_key("--limit") {
                return CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!(
                        "{spelling}: --limit is a passive status read filter, not a handoff batch size"
                    )],
                    rc: 2,
                };
            }
            if apply {
                if seat.is_empty() {
                    return CliAnswer {
                        lines: Vec::new(),
                        notes: vec![format!("{spelling}: --apply needs a caller seat or --seat NAME")],
                        rc: 2,
                    };
                }
                custody.wall_handoff(&seat, true, caller_seat)
            } else {
                let limit = match values.get("--limit") {
                    Some(raw) => match raw.parse::<u64>() {
                        Ok(limit) => Some(limit),
                        Err(_) => {
                            return CliAnswer {
                                lines: Vec::new(),
                                notes: vec![format!("{spelling}: limit must be a nonnegative integer")],
                                rc: 2,
                            }
                        }
                    },
                    None => None,
                };
                if limit.is_some_and(|l| l.to_string() != values["--limit"]) {
                    // unreachable; kept for clarity
                }
                custody.status(&seat, limit)
            }
        }
        "advisor" => {
            if seat.is_empty() || !values.contains_key("--row") {
                return CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!("{spelling}: advisor needs --row ID and a caller seat or --seat NAME")],
                    rc: 2,
                };
            }
            custody.advise(&seat, values["--row"].as_str())
        }
        _ => unreachable!("parse_args refuses unknown verbs"),
    };
    answer(&doc, &flags)
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    /// capacity.py slots_memo_state: `doc.get("v") == SLOTS_MEMO_VERSION`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn a_slots_memo_whose_version_is_a_float_one_is_fresh() {
        let root = std::env::temp_dir().join(format!("g5custodyv1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        for (v, want) in [(json!(1.0), "fresh"), (json!(true), "fresh"), (json!("1"), "stale")] {
            std::fs::write(root.join(".state/stopguard-slots-s1.json"), json!({"v": v, "seat": "s1", "at": 990.0}).to_string()).unwrap();
            assert_eq!(slots_memo(&root, "s1", 1000.0, 300.0).2, want, "v {v}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn audit16_slots_memo_rejects_path_traversal_seat() {
        let root = std::env::temp_dir().join(format!("g5custody-audit16-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seat = "x/../../outside";
        std::fs::create_dir_all(root.join(".state/stopguard-slots-x")).unwrap();
        std::fs::write(
            root.join("outside.json"),
            json!({"v": 1, "seat": seat, "at": 990.0}).to_string(),
        )
        .unwrap();
        let (memo, _why, state) = slots_memo(&root, seat, 1000.0, 300.0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(memo.is_none(), "slots_memo must reject traversal seat name");
        assert_ne!(state, "fresh", "slots_memo must not load outside file via traversal");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn pools_reading_rejects_path_traversal_and_absolute_snapshot_name() {
        let outer = std::env::temp_dir().join(format!("g5-custody-w3-pools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let root = outer.join("root");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let payload = json!({
            "ts": 100.0,
            "fresh_until": 200.0,
            "pools": [{"family": "claude", "pct": 99.0}]
        })
        .to_string();
        let evil = outer.join("evil.json");
        std::fs::write(&evil, &payload).unwrap();
        std::fs::write(root.join(".state").join("even-pace.json"), &payload).unwrap();

        let (pools_rel, why_rel) = pools_reading(&root, 150.0, "../../evil.json");
        assert!(pools_rel.is_empty() && why_rel.is_some(), "relative traversal must be refused");

        let (pools_abs, why_abs) = pools_reading(&root, 150.0, evil.to_str().unwrap());
        assert!(pools_abs.is_empty() && why_abs.is_some(), "absolute snapshot_name must be refused");

        let (pools_ok, why_ok) = pools_reading(&root, 150.0, "even-pace.json");
        let _ = std::fs::remove_dir_all(&outer);
        assert_eq!(pools_ok.len(), 1, "valid basename snapshot must still read");
        assert!(why_ok.is_none());
    }

    /// The custody-outbox tick takes the store document once per pass, not once per user of it (fingerprint, its
    /// re-stamp, the fold, expire_leases, refill's two settings loads, the claim). Two unchanged passes over a
    /// temp store: the second reads the document at most 3 times (the pass's read, and the leases it writes).
    #[test]
    fn an_outbox_tick_reads_the_store_document_once() {
        let dir = std::env::temp_dir().join(format!("g5-custody-w3-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state_root = dir.join("state");
        let chat_dir = state_root.join("chat");
        let fab_global = dir.join("fab").join("_global");
        for d in [&global, &chat_dir, &state_root.join("seats"), &global.join(".state"), &fab_global] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            global.join("settings.json"),
            json!({"custody.trust": "propose", "tasks.fab_home": dir.join("fab").to_string_lossy()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"projects": {"proj": {"path": dir.join("repo").to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            fab_global.join("tasks.jsonl"),
            json!({"id": "task/1", "project": "proj", "status": "open", "owner": Value::Null,
                   "title": "refill me", "priority": "P1", "refs": [], "ts": "2026-12-05T00:00:00Z"})
            .to_string() + "\n",
        )
        .unwrap();
        std::fs::write(
            fab_global.join("ledger-routes.json"),
            json!({"schema": 1, "kind": "fab-ledger-routes", "projects": {}}).to_string(),
        )
        .unwrap();
        let t = clock::now();
        std::fs::write(
            state_root.join("seats/alice.json"),
            json!({"name": "alice", "family": "claude", "room": "proj"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/stopguard-slots-alice.json"),
            json!({"v": 1, "seat": "alice", "at": t, "project": "proj", "family": "claude", "running": 0, "effective": 6}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/even-pace.json"),
            json!({"ts": t, "fresh_until": t + 600.0,
                   "pools": [{"family": "claude", "scope": "shared", "left_pct": 80.0, "state": "ON PACE", "quota_known": true}]})
            .to_string(),
        )
        .unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root: state_root.clone(), chat_dir: chat_dir.clone() };
        let custody = Custody::open(&global, &domain, &st);
        // Settle: the first pass acquires the reading and proposes; the second stabilizes the fingerprint the hold
        // compares (the proposal's receipt moved it).
        let _ = custody.outbox_tick(t + 60.0);
        let _ = custody.outbox_tick(t + 120.0);

        let before = crate::custody::store_reads();
        let tick = custody.outbox_tick(t + 180.0);
        let reads = crate::custody::store_reads() - before;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tick["state"].as_str(), Some("OK"), "{tick}");
        assert_eq!(tick["refill"]["replay"].as_bool(), Some(true), "the fixture must reach the claim's replay: {tick}");
        assert!(
            reads <= 3,
            "an unchanged outbox tick read the custody store {reads} times (at most 3: one pass, plus the leases it \
             writes); it takes the document once per pass, not per user of it: {tick}"
        );
    }

    /// The outbox tooth above pins a read-only tick; this one pins the ACTING path: a tick whose refill really WRITES
    /// (the first propose claim records its receipt). `Store::change` refreshes the summary (`cache_after_write`)
    /// after its write, so the rest of the tick reads the changed document from the summary: the acting tick takes
    /// the store 2 times (its one pass read, and the fold's), 4 when `cache_after_write` is removed from
    /// `Store::change` (measured). The read after the tick is then 0, and the next tick 0, both taking the whole 2+
    /// MiB store again when the summary is not refreshed. The fixture is multi-MiB on purpose: a summary miss is only
    /// visible as a read when the document is big enough that nobody would read it by accident.
    #[test]
    fn a_tick_that_writes_leaves_the_summary_answering_it_without_a_full_read() {
        let dir = std::env::temp_dir().join(format!("g5-custody-w3-write-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state_root = dir.join("state");
        let chat_dir = state_root.join("chat");
        let fab_global = dir.join("fab").join("_global");
        for d in [&global, &chat_dir, &state_root.join("seats"), &global.join(".state"), &fab_global] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            global.join("settings.json"),
            json!({"custody.trust": "propose", "tasks.fab_home": dir.join("fab").to_string_lossy()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"projects": {"proj": {"path": dir.join("repo").to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        // 180 rows of 12 KiB bodies: the fold carries them into custody.json's `bodies`, so the store is 2+ MiB.
        let pad = "p".repeat(12_000);
        let mut lines = String::new();
        for i in 1..=180 {
            let line = json!({
                "id": format!("task/{i}"), "project": "proj", "status": "open", "owner": Value::Null,
                "title": format!("refill task {i}"), "body": pad, "priority": "P1", "refs": [],
                "ts": "2026-12-05T00:00:00Z"
            })
            .to_string();
            lines.push_str(&line);
            lines.push('\n');
        }
        std::fs::write(fab_global.join("tasks.jsonl"), lines).unwrap();
        std::fs::write(
            fab_global.join("ledger-routes.json"),
            json!({"schema": 1, "kind": "fab-ledger-routes", "projects": {}}).to_string(),
        )
        .unwrap();
        let t = clock::now();
        std::fs::write(
            state_root.join("seats/alice.json"),
            json!({"name": "alice", "family": "claude", "room": "proj"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/stopguard-slots-alice.json"),
            json!({"v": 1, "seat": "alice", "at": t, "project": "proj", "family": "claude", "running": 0, "effective": 6}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/even-pace.json"),
            json!({"ts": t, "fresh_until": t + 600.0,
                   "pools": [{"family": "claude", "scope": "shared", "left_pct": 80.0, "state": "ON PACE", "quota_known": true}]})
            .to_string(),
        )
        .unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        // The first tick proposes a claim: a real change write (a receipt is recorded), not a read-only tick.
        let before = crate::custody::store_reads();
        let acting = custody.outbox_tick(t);
        let acting_reads = crate::custody::store_reads() - before;
        assert_eq!(acting["state"].as_str(), Some("OK"), "acting tick: {acting}");
        assert_eq!(acting["refill"]["state"].as_str(), Some("proposed"), "acting tick: {acting}");
        assert!(
            acting["refill"].get("replay").is_none_or(Value::is_null),
            "the acting tick must be the first ask, not a replay: {acting}"
        );
        assert!(
            acting_reads <= 2,
            "the tick that wrote took the custody store {acting_reads} times (at most 2: its pass read, and the \
             fold's); a write that only cleared the summary makes it 4, each a full read of the 2+ MiB store: {acting}"
        );
        let store_len = std::fs::metadata(global.join(&st.custody_store_file)).expect("custody.json").len();
        assert!(store_len >= 2_000_000, "fixture custody.json must be >= 2 MiB, got {store_len} B");

        // The write is published; the summary must now answer it, so this read of it takes the store 0 times. (The
        // outbox's own `refresh_hold_fp` at the end of the tick already asked the summary, so this one is a cache hit.)
        let before = crate::custody::store_reads();
        let digest = custody.digest(8);
        let reads = crate::custody::store_reads() - before;
        let rid = digest["items"][0]["id"].as_str().unwrap_or("");
        assert_eq!(
            rid,
            acting["refill"]["receipt_id"].as_str().unwrap_or("-"),
            "the summary must carry the write's receipt, not the pre-write document: {digest}"
        );
        assert_eq!(
            reads, 0,
            "the summary read after a tick that wrote took the custody store {reads} more time(s); the write must \
             refresh the cached summary (cache_after_write) instead of invalidating it into a full re-read"
        );

        // And the next tick, unchanged, stays at 0 full reads of the store.
        let before = crate::custody::store_reads();
        let next = custody.outbox_tick(t + 60.0);
        let reads = crate::custody::store_reads() - before;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(next["state"].as_str(), Some("OK"), "next tick: {next}");
        assert_eq!(next["refill"]["replay"].as_bool(), Some(true), "next tick: {next}");
        assert_eq!(reads, 0, "the tick after a write read the custody store {reads} time(s): {next}");
    }

    #[test]
    fn slots_memo_reports_dangling_symlink_as_other_not_missing() {
        let root = std::env::temp_dir().join(format!("g5-custody-w3-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state_dir = root.join(".state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::os::unix::fs::symlink(
            state_dir.join("nonexistent.json"),
            state_dir.join("stopguard-slots-lead.json"),
        )
        .unwrap();

        let (memo, _why, state) = slots_memo(&root, "lead", 1000.0, 300.0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(memo.is_none());
        assert_eq!(state, "other", "dangling symlink must be reported as other, not missing");
    }

    #[test]
    fn t14079_runnext_owner_first_controls_pull_ordering() {
        let agent_older = json!({
            "id": "task/1",
            "priority": "P1",
            "status": "open",
            "created": "2026-12-01T00:00:00Z",
            "origin": "agent",
            "title": "older agent row"
        });
        let owner_newer = json!({
            "id": "task/2",
            "priority": "P1",
            "status": "open",
            "created": "2026-12-02T00:00:00Z",
            "origin": "owner",
            "title": "newer owner row"
        });

        let st_true = Settings::from_values(&Map::new()).unwrap();
        let rows_true = ordered(board_order(vec![agent_older.clone(), owner_newer.clone()], &st_true), &st_true);
        assert_eq!(rows_true[0]["id"], "task/2", "default runnext.owner_first=true must put owner row first");

        let mut map = Map::new();
        map.insert("runnext.owner_first".into(), json!(false));
        let st_false = Settings::from_values(&map).unwrap();
        let rows_false = ordered(board_order(vec![agent_older, owner_newer], &st_false), &st_false);
        assert_eq!(
            rows_false[0]["id"], "task/1",
            "runnext.owner_first=false must preserve board order (older agent row first)"
        );
    }

    #[test]
    fn ordered_refs_matches_ordered_board_order_across_ranks_origins_and_ties() {
        let rows = vec![
            json!({"id": "task/10", "priority": "P2", "status": "open", "origin": "owner", "ts": "2026-12-01T00:00:00Z"}),
            json!({"id": "task/2", "priority": "P1", "status": "open", "origin": "agent", "ts": "2026-12-01T00:00:00Z"}),
            json!({"id": "task/3", "priority": "P1", "status": "open", "origin": "owner", "ts": "2026-12-05T00:00:00Z"}),
            json!({"id": "task/1", "priority": "P0", "status": "open", "origin": "agent", "ts": "2026-12-02T00:00:00Z"}),
            json!({"id": "task/4", "priority": "P1", "status": "open", "origin": "owner", "ts": "2026-12-01T00:00:00Z"}),
            json!({"id": "task/5", "priority": "P1", "status": "open", "origin": "agent", "ts": "2026-12-01T00:00:00Z"}),
        ];
        for owner_first in [true, false] {
            let mut vals = Map::new();
            vals.insert("runnext.owner_first".into(), json!(owner_first));
            let st = Settings::from_values(&vals).unwrap();
            let owned_ids: Vec<String> = ordered(board_order(rows.clone(), &st), &st)
                .into_iter()
                .map(|v| v["id"].as_str().unwrap().to_owned())
                .collect();
            let ref_ids: Vec<String> = ordered_refs(rows.iter().collect(), &st)
                .into_iter()
                .map(|v| v["id"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(ref_ids, owned_ids, "owner_first={owner_first}");
        }
    }

    fn seed_outbox_fixture(tag: &str, rows: usize) -> (PathBuf, PathBuf, PathBuf, PathBuf, f64) {
        let dir = std::env::temp_dir().join(format!("g5-custody-w3-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state_root = dir.join("state");
        let chat_dir = state_root.join("chat");
        let fab_global = dir.join("fab").join("_global");
        for d in [&global, &chat_dir, &state_root.join("seats"), &global.join(".state"), &fab_global] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            global.join("settings.json"),
            json!({"custody.trust": "propose", "tasks.fab_home": dir.join("fab").to_string_lossy()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"projects": {"proj": {"path": dir.join("repo").to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        let mut lines = String::new();
        for i in 1..=rows {
            let line = json!({
                "id": format!("task/{i}"),
                "project": "proj",
                "status": "open",
                "owner": Value::Null,
                "title": format!("refill task {i}"),
                "priority": "P1",
                "refs": [],
                "ts": "2026-12-05T00:00:00Z"
            })
            .to_string();
            lines.push_str(&line);
            lines.push('\n');
        }
        std::fs::write(fab_global.join("tasks.jsonl"), lines).unwrap();
        std::fs::write(
            fab_global.join("ledger-routes.json"),
            json!({"schema": 1, "kind": "fab-ledger-routes", "projects": {}}).to_string(),
        )
        .unwrap();
        let t = clock::now();
        std::fs::write(
            state_root.join("seats/alice.json"),
            json!({"name": "alice", "family": "claude", "room": "proj"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/stopguard-slots-alice.json"),
            json!({"v": 1, "seat": "alice", "at": t, "project": "proj", "family": "claude", "running": 0, "effective": 6}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/even-pace.json"),
            json!({"ts": t, "fresh_until": t + 600.0,
                   "pools": [{"family": "claude", "scope": "shared", "left_pct": 80.0, "state": "ON PACE", "quota_known": true}]})
            .to_string(),
        )
        .unwrap();
        (dir, global, state_root, chat_dir, t)
    }

    #[test]
    fn invalid_wall_park_holds_only_that_seat_and_does_not_freeze_custody_outbox() {
        let (dir, global, state_root, chat_dir, t) = seed_outbox_fixture("bad-wall-park", 8);
        std::fs::write(
            state_root.join("seats/bob.json"),
            json!({
                "seat": "bob",
                "harness": "vendor-cli",
                "family": "claude",
                "room": "proj",
                "wall_park": {
                    "binding": {
                        "seat": "old-bob",
                        "harness": "vendor-cli",
                        "worktree": "/tmp/old-bob",
                        "agent_cmd": "agent",
                        "pane_host": "orca",
                        "handle": "term_1"
                    },
                    "hold": "watch",
                    "id": "deadbeef",
                    "phase": "cancelled",
                    "process": {"pid": 42, "starttime": 100},
                    "reset_at": t + 3600.0
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join(".state/stopguard-slots-bob.json"),
            json!({"v": 1, "seat": "bob", "at": t, "project": "proj", "family": "claude", "running": 0, "effective": 6}).to_string(),
        )
        .unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        let first = custody.outbox_tick(t);
        assert_eq!(first["state"].as_str(), Some("OK"), "one seat's invalid wall_park must not abort fleet reading: {first}");
        assert_eq!(first["seat"].as_str(), Some("alice"), "invalid wall_park seat must be excluded from refill: {first}");
        assert_eq!(first["refill"]["state"].as_str(), Some("proposed"), "{first}");

        let store_doc: Value = serde_json::from_slice(&std::fs::read(global.join("custody.json")).unwrap()).unwrap();
        let bob_body = &store_doc["bodies"]["seat"]["bob"];
        assert_eq!(bob_body["parked"].as_bool(), Some(true), "bob must be held parked: {bob_body}");
        assert_eq!(bob_body["walled"].as_bool(), Some(false), "unreadable wall_park must not claim a proven wall: {bob_body}");
        assert_eq!(bob_body["why"].as_str(), Some("wall park custody UNKNOWN"), "{bob_body}");

        // Next tick stays warm on the held snapshot: 0 store reads, 0 row re-hashes, 0 snapshot clones.
        let before_reads = crate::custody::store_reads();
        let before_hashes = row_revs_hashed();
        let before_clones = snap_clones();
        let steady = custody.outbox_tick(t + 60.0);
        let reads = crate::custody::store_reads() - before_reads;
        let hashes = row_revs_hashed() - before_hashes;
        let clones = snap_clones() - before_clones;
        let bob_advice = custody.advise("bob", "task/1");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(bob_advice["state"].as_str(), Some("FAIL"), "advise must refuse the held seat: {bob_advice}");
        assert_eq!(steady["state"].as_str(), Some("OK"), "{steady}");
        assert_eq!(steady["seat"].as_str(), Some("alice"), "bob must remain excluded on subsequent ticks: {steady}");
        assert_eq!(steady["refill"]["replay"].as_bool(), Some(true), "{steady}");
        assert_eq!(reads, 0, "steady tick after recovery must not re-read custody.json");
        assert_eq!(hashes, 0, "steady tick must not re-hash task rows");
        assert_eq!(clones, 0, "steady tick must redate held snapshot in place without cloning");
    }

    #[test]
    fn failed_seat_read_aborts_before_hashing_task_rows() {
        let (dir, global, state_root, chat_dir, t) = seed_outbox_fixture("fail-fast-seats", 600);
        std::fs::write(state_root.join("seats/broken.json"), b"{not json").unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        let before_hashes = row_revs_hashed();
        for n in 0..5 {
            let tick = custody.outbox_tick(t + 60.0 * n as f64);
            assert_eq!(tick["state"].as_str(), Some("UNKNOWN"), "corrupt seat file must still fail closed: {tick}");
        }
        let hashes = row_revs_hashed() - before_hashes;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            hashes, 0,
            "failed seat reads hashed {hashes} task rows before aborting; seats must validate before row projection"
        );
    }

    #[test]
    fn reading_reuses_cached_row_revisions_and_held_tick_avoids_snapshot_clone() {
        // 1) Canonical revision parity against json::encode_compact_sorted on nested/escaped/numeric JSON.
        let sample = json!({
            "z": [1, {"b": "quote\"slash\\nl\n", "a": true}, null, 3.5],
            "a": {"d": 0, "c": "unicode-\u{2603}"},
            "m": "value"
        });
        let legacy_hex = fleetd_infra::crypto::sha256_hex(
            json::encode_compact_sorted(&sample).unwrap().as_bytes(),
        );
        let legacy_rev = Value::from(u64::from_str_radix(&legacy_hex[..16], 16).unwrap());
        let mut buf = Vec::new();
        let fast_rev = revision_map_with_buf(sample.as_object().unwrap(), &mut buf);
        assert_eq!(fast_rev, legacy_rev, "zero-clone sorted revision must match encode_compact_sorted bit-for-bit");
        assert_eq!(revision(&sample), legacy_rev);
        assert!(!value_bit_eq(&json!(1), &json!(1.0)), "int vs float must not alias in row revision cache");
        assert!(!value_bit_eq(&json!(-0.0), &json!(0.0)), "signed zero must not alias in row revision cache");

        // 2) Incremental per-row revision cache + zero-clone held outbox ticks.
        let (dir, global, state_root, chat_dir, t) = seed_outbox_fixture("row-rev-cache", 600);
        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        let before = row_revs_hashed();
        let t_cold = std::time::Instant::now();
        let first = custody.outbox_tick(t);
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        let cold_hashes = row_revs_hashed() - before;
        assert_eq!(first["state"].as_str(), Some("OK"), "{first}");
        assert_eq!(cold_hashes, 600, "cold reading hashes each of the 600 rows once");

        // Second reading with unchanged union reuses all 600 cached (native_rev, source_rev) pairs.
        let before = row_revs_hashed();
        let t_warm = std::time::Instant::now();
        let adv1 = custody.advise("alice", "task/1");
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_hashes = row_revs_hashed() - before;
        assert_eq!(adv1["state"].as_str(), Some("OK"), "{adv1}");
        assert_eq!(warm_hashes, 0, "unchanged task_view must hash 0 rows on repeated reading");

        // Append an update to 1 row; only that 1 changed row should re-hash even when refold yields fresh Arcs.
        let tasks_path = dir.join("fab/_global/tasks.jsonl");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tasks_path).unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "id": "task/1",
                    "project": "proj",
                    "status": "open",
                    "owner": Value::Null,
                    "title": "refill task 1 updated",
                    "priority": "P1",
                    "refs": [],
                    "ts": "2026-12-05T00:00:00Z"
                })
            )
            .unwrap();
        }

        let before = row_revs_hashed();
        let t_delta = std::time::Instant::now();
        let adv2 = custody.advise("alice", "task/1");
        let delta_ms = t_delta.elapsed().as_secs_f64() * 1000.0;
        let delta_hashes = row_revs_hashed() - before;
        assert_eq!(adv2["state"].as_str(), Some("OK"), "{adv2}");
        assert_eq!(delta_hashes, 1, "updating 1 of 600 rows must re-hash only that 1 row, got {delta_hashes}");

        // Settle the hold after the advise snapshot moved custody.json, then run 5 steady ticks:
        // 0 store reads, 0 row hashes, 0 snapshot clones.
        let _ = custody.outbox_tick(t + 60.0);
        let before_reads = crate::custody::store_reads();
        let before_hashes = row_revs_hashed();
        let before_clones = snap_clones();
        let t0 = std::time::Instant::now();
        for n in 2..=6 {
            let tick = custody.outbox_tick(t + 60.0 * n as f64);
            assert_eq!(tick["state"].as_str(), Some("OK"), "tick {n}: {tick}");
            assert_eq!(tick["refill"]["replay"].as_bool(), Some(true), "tick {n}: {tick}");
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let reads = crate::custody::store_reads() - before_reads;
        let hashes = row_revs_hashed() - before_hashes;
        let clones = snap_clones() - before_clones;
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!(
            "MEASURE 600 rows: cold={cold_ms:.2}ms (600 hashes) warm={warm_ms:.2}ms (0 hashes) delta_1row={delta_ms:.2}ms (1 hash) steady_5ticks={elapsed_ms:.2}ms ({:.2}ms/call)",
            elapsed_ms / 5.0
        );
        assert_eq!(reads, 0, "steady held ticks must perform 0 store reads");
        assert_eq!(hashes, 0, "steady held ticks must perform 0 row hashes");
        assert_eq!(clones, 0, "steady held ticks must perform 0 snapshot clones");
    }
}
