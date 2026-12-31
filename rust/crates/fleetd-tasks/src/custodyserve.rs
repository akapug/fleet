
use fleetd_infra::filecache::FileStamp;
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

/// Filename of the published common capacity snapshot under `<global>/.state/` (matches `fleetd_planner::publisher::SNAPSHOT_NAME`).
const SNAPSHOT_NAME: &str = "even-pace.json";

const POLICY_KEYS: [&str; 6] = [
    "actuators.enabled",
    "subagent_cap.default",
    "subagent_cap.by_family",
    "seats.native_family",
    "capacity.provider_families",
    "stopguard.slots_memo_s",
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

fn admission_body(row: &crate::ledger::Row) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in row {
        let kept = match value.as_array().filter(|_| key == "comments") {
            Some(all) => {
                let said: Vec<Value> = all.iter().filter(|c| admission_comment(c)).cloned().collect();
                if said.is_empty() {
                    continue;
                }
                Value::Array(said)
            }
            None => value.clone(),
        };
        out.insert(key.clone(), kept);
    }
    out
}

/// Whether the custody reading keeps `comment`: it says something to the admission — a block, handoff or unblock
/// event, a row end-verdict or its lift, or a HOLD/DROP mark or its lift.
fn admission_comment(comment: &Value) -> bool {
    !fleetd_bones::row_block::comment_events(comment).is_empty()
        || comment.get("text").and_then(Value::as_str).is_some_and(|t| {
            crate::brief::verdict_comment(t) || crate::actuator::mark_comment(t)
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
    /// bit-exact structural fallback across refolded or overlaid `Arc<Row>` allocations): both revisions cover the whole
    /// row, the body is [`admission_body`]'s.
    fn project_rows(&self, view: &Arc<union::View>) -> Map<String, Value> {
        let mut cache = self.rows_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut hash_buf = Vec::with_capacity(ROW_HASH_BUF_CAPACITY);
        let mut rows = Map::new();
        let mut next_revs = BTreeMap::new();
        for (rid, row) in view.iter() {
            let (native_rev, source_rev) = match cache.revs.get(rid) {
                Some((cached_row, native, source))
                    if Arc::ptr_eq(cached_row, row) || map_bit_eq(cached_row, row) =>
                {
                    (native.clone(), source.clone())
                }
                _ => {
                    #[cfg(test)]
                    ROW_REVS_HASHED.with(|n| n.set(n.get() + 1));
                    let mut value = (**row).clone();
                    value.insert("id".into(), Value::String(rid.clone()));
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
            let mut value = admission_body(row);
            value.insert("id".into(), Value::String(rid.clone()));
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
        let today = Today::of(&self.estate.root);
        for (rid, row) in view.iter() {
            if row.get("status").and_then(Value::as_str) != Some("open") {
                continue;
            }
            if let Some(project) = project {
                if row.get("project").and_then(Value::as_str).map(|p| today.name(p)) != Some(today.name(project)) {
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
        let tier_words = crate::brief::tier_brief_words(&crate::resident::values_arc(&self.estate.root));
        let mut brief_cache = crate::brief::PassCache::default();
        for row in rows {
            if truthy(&row["owner"])
                || row.as_object().and_then(crate::record::work_status) != Some("open")
                || !crate::actuator::serves_of(target, row, &live.any_project)
            {
                continue;
            }
            if let Some(hold) = row.as_object().and_then(|map| {
                crate::brief::takes_away_hold_cached(&self.estate.root, map, target["family"].as_str(), &tier_words, &mut brief_cache)
            }) {
                reasons.push(json!({"state": "ok", "why": format!("{}: {hold}", row["id"].as_str().unwrap_or(""))}));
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
        let mut pass = crate::wallhandoff::Pass::default();
        let reliability = crate::wallhandoff::unbound_reliability;
        let wall = crate::wallhandoff::Wall {
            custody: &self.actuator,
            read: None,
            reliability: &reliability,
            actor,
        };
        crate::wallhandoff::wall_handoff(&wall, seat, approve, &mut pass)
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
    let (rank, sort) = record::rank_key(map, &st.labels);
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
                Some(map) => record::rank_key(map, &st.labels).0,
                None => record::rank_key(&Map::new(), &st.labels).0,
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
pub(crate) fn ordered_refs<'a>(rows: Vec<&'a Value>, st: &Settings) -> Vec<&'a Value> {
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

type StampedEntry<T> = (PathBuf, FileStamp, std::sync::Arc<T>);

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
    let label = label?.trim();
    if label.is_empty() {
        return None;
    }
    project_index(root)?.resolve(label)
}

/// Every `(old name, the project that leads it on)` pair the registry records; an old name two projects claim is none.
pub(crate) fn led_on(root: &Path) -> Vec<(String, String)> {
    let Some(index) = project_index(root) else { return Vec::new() };
    index.aliases.iter().filter(|(old, now)| index.resolve(old) == **now).filter_map(|(old, now)| Some((old.clone(), now.clone()?))).collect()
}

/// The projects' names of today ([`led_on`]). A task row keeps the word its project had when it was filed; whoever counts,
/// lists or compares rows by project asks here, so that the rows of a renamed or merged project stay together. The registry
/// is read at the first name asked for: a pass over no rows reads nothing.
#[derive(Default)]
pub(crate) struct Today { root: std::path::PathBuf, led: std::sync::OnceLock<BTreeMap<String, String>> }

impl Today {
    pub fn of(root: &Path) -> Self { Self { root: root.to_path_buf(), led: Default::default() } }

    fn now(&self, said: &str) -> Option<&str> {
        self.led.get_or_init(|| if self.root.as_os_str().is_empty() { BTreeMap::new() } else { led_on(&self.root).into_iter().collect() }).get(said).map(String::as_str)
    }

    pub fn name<'a>(&'a self, said: &'a str) -> &'a str { self.now(said).unwrap_or(said) }

    pub fn row(&self, row: &mut Map<String, Value>) {
        for key in ["about", "project"] {
            if let Some(now) = row.get(key).and_then(Value::as_str).and_then(|p| self.now(p)) { row.insert(key.into(), now.into()); }
        }
    }
}

fn project_index(root: &Path) -> Option<std::sync::Arc<ProjectIndex>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<ProjectCacheEntry>>> =
        std::sync::OnceLock::new();
    let Ok(registry) = fleetd_infra::fs::shared_target(&root.join("registry.json")) else {
        return None;
    };
    // The authored layer lies beside the registry where one folder holds both, else in the fab home's `_global` (the hub),
    // paired with the registry's own folder so a front's link to `<fleet>/_global/registry.json` reads `<fab>/_global`.
    let authored = registry
        .parent()
        .map(|dir| dir.join("registry-authored.json"))
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .or_else(|| Some(fleetd_infra::fabhome::for_global(registry.parent().unwrap_or(root)).join("_global/registry-authored.json")))
        .and_then(|p| fleetd_infra::fs::shared_target(&p).ok());
    let reg_stat = fleetd_infra::filecache::settled_file(&registry);
    let auth_stat = match authored.as_deref() {
        None => Some((None, true)),
        Some(p) => match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((None, true)),
            _ => fleetd_infra::filecache::settled_file(p).map(|(s, settled)| (Some(s), settled)),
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
            fleetd_infra::filecache::touch(&mut held, pos);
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
                fleetd_infra::filecache::hold_newest(&mut held, 16, (registry, r_stamp, a_stamp, std::sync::Arc::clone(&parsed)), |a, b| a.0 == b.0);
            }
            parsed
        }
    };
    Some(index)
}

pub fn slots_memo(
    root: &Path,
    seat: &str,
    now: f64,
    memo_s: f64,
) -> (Option<Value>, Option<String>, &'static str) {
    slots_memo_in(root, None, seat, now, memo_s)
}

fn slots_memo_in(
    root: &Path,
    dir: Option<&Path>,
    seat: &str,
    now: f64,
    memo_s: f64,
) -> (Option<Value>, Option<String>, &'static str) {
    let (doc, at) = match named_slots_memo(root, dir, seat) {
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
    named_slots_memo(root, None, seat).ok().and_then(|(_, at)| at).filter(|at| at.is_finite() && *at >= 0.0)
}

/// A slots memo doc that names its seat, with its `at` when the doc is v1.
type NamedMemo = (std::sync::Arc<Value>, Option<f64>);

/// The seat's slots memo doc when it reads as an object naming this seat, with its `at` when the doc is v1; Err: why it did not, and the memo state word (`missing` or `other`).
fn named_slots_memo(root: &Path, dir: Option<&Path>, seat: &str) -> Result<NamedMemo, (String, &'static str)> {
    if seat.is_empty() || seat == "." || seat == ".." || seat.contains(['/', '\\', '\0']) {
        return Err((format!("the resident slots memo for {seat} did not read"), "other"));
    }
    let path = match dir {
        Some(dir) => crate::lane_census::slots_memo_file(dir, seat),
        None => crate::lane_census::slots_memo_path(root, &crate::resident::values_arc(root), seat),
    };
    let doc: Option<std::sync::Arc<Value>> = fleetd_infra::fs::read_no_follow(&path, 65536, false)
        .ok()
        .and_then(|(bytes, _)| json::decode(&bytes).ok())
        .filter(|d: &Value| d.is_object())
        .map(std::sync::Arc::new);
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
    let stat = fleetd_infra::filecache::settled_file(&path);
    let cache = CACHE.get_or_init(Default::default);
    let cached = if let Some((stamp, true)) = stat {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let v = std::sync::Arc::clone(&held[pos].2);
            fleetd_infra::filecache::touch(&mut held, pos);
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
                        fleetd_infra::filecache::hold_newest(&mut held, 16, (path.clone(), stamp, std::sync::Arc::clone(&doc)), |a, b| a.0 == b.0);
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

fn execution_reading(root: &Path, st: &Settings, name: &str) -> (Value, String) {
    let book = crate::custody::Book::open(root, st);
    let grants = match book.read() {
        Ok(grants) => grants,
        Err(why) => return (Value::Null, format!("the lane custody ledger did not read: {why}")),
    };
    if !book.path().exists() {
        return (Value::Null, "the lane custody ledger is absent".to_owned());
    }
    let mut rows = Vec::new();
    for (resource, grant) in grants.all_live() {
        if grant.get("holder").and_then(Value::as_str) != Some(name) {
            continue;
        }
        let lane = crate::custody::worktree_lane(resource).unwrap_or(resource);
        let row = grant
            .get("task")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| crate::custody::lane_task_ids(lane).into_iter().next());
        rows.push(json!({
            "agent": name,
            "row": row,
            "lane": lane,
            "running": true,
            "shells": null,
        }));
    }
    (Value::Array(rows), String::new())
}

#[allow(clippy::too_many_arguments)]
fn seat_reading(
    estate: &Estate,
    rest_dir: &Path,
    doc: &Map<String, Value>,
    slots_dir: &Path,
    register: &Register,
    st: &Settings,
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
    let (memo, memo_why, _state) = slots_memo_in(root, Some(slots_dir), name, now, memo_s);
    let rest: lifecycle::RestReading = fleetd_seats::wake::read::rest_record_in(rest_dir, name).into();
    let held = rest.standing(now).cloned();
    let rest_why = match &rest {
        lifecycle::RestReading::Unreadable(why) => Some(why.clone()),
        _ => None,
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
    let (execution_rows, execution_why) = execution_reading(root, st, name);
    let execution_fence = execution_fence(&execution_rows);
    // No lane-end reader and no process census are bound: running_rows stays empty, program_alive absent.
    let lanes_why = "no lane-end reader is bound here";
    let (width, width_why) = declared_width(doc, memo.as_ref(), family);
    let (door_walled, door_why) = match fleetd_seats::walldoor::Door::new(root).walled_until(name, now) {
        Ok(w) => (w && held.is_some(), None),
        Err(why) => (false, Some(why)),
    };
    let mut why = rest_why
        .clone()
        .or_else(|| door_why.clone())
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
        Value::Bool(door_walled || resting || rest_why.is_some() || door_why.is_some()),
    );
    seat.insert("walled".into(), Value::Bool(door_walled));
    seat.insert("running_rows".into(), json!([]));
    seat.insert("execution_rows".into(), execution_rows);
    let execution_why = if execution_why.is_empty() {
        Value::Null
    } else {
        Value::String(execution_why)
    };
    seat.insert("execution_why".into(), execution_why.clone());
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
    let rest_dir = lifecycle::rest_dir(&estate.root);
    let slots_dir = crate::lane_census::slots_dir(&estate.root, &doc);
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
            &slots_dir,
            &register,
            &st,
            &name,
            &record_value,
            &finished,
            now,
        )?;
        seats.insert(name, body);
    }
    let rows = estate.project_rows(&view);
    let (pools, pools_why) = pools_reading(&estate.root, now, SNAPSHOT_NAME);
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
        let today = Today::of(&estate.root);
        if row_project.is_empty() || today.name(row_project) != today.name(seat_project) {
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
            crate::actuator::row_ready_state_in(&row, seat_name, body.get("source").is_some(), Some(&estate.root))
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
    let addressed = fleetd_chat::store::address_dm_text(seat, text);
    fleetd_chat::post::machine_row_next(&store, &room, subsystem, &addressed, seed.as_ref(), Some(key), next)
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
        std::fs::write(root.join("settings.json"), json!({"planner.slots_dir": "slots"}).to_string()).unwrap();
        std::fs::create_dir_all(root.join("slots")).unwrap();
        std::fs::write(
            root.join("slots/stopguard-slots-s1.json"),
            json!({"v": 1, "seat": "s1", "at": 990.0, "free": 7}).to_string(),
        )
        .unwrap();
        let (doc, _why, state_word) = slots_memo(&root, "s1", 1000.0, 300.0);
        assert_eq!(state_word, "fresh", "a memo under planner.slots_dir must read fresh");
        assert_eq!(doc.expect("slots_dir memo")["free"], json!(7), "the doc must come from planner.slots_dir");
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

    /// A changed, turned over or cut memo is answered as it reads now: the doc a seat's file holds, never a copy of what it held before, and a deleted memo answers missing.
    #[test]
    fn slots_memo_answers_a_changed_and_a_deleted_memo_as_they_read_now() {
        let root = std::env::temp_dir().join(format!("g5-custody-w3-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let memo = |seat: &str, free: i64, at: f64| {
            json!({"v": 1, "seat": seat, "project": "alpha", "family": "claude",
                   "running": 1, "effective": 4, "free": free, "at": at}).to_string()
        };
        std::fs::write(state.join("stopguard-slots-lead.json"), memo("lead", 3, 970.0)).unwrap();
        let (doc, _why, state_word) = slots_memo(&root, "lead", 1000.0, 300.0);
        assert_eq!(state_word, "fresh");
        assert_eq!(doc.expect("doc")["free"], json!(3));

        // An atomic replace is answered as the new file reads: free 3 becomes 0 at once.
        let tmp = state.join("stopguard-slots-lead.tmp");
        std::fs::write(&tmp, memo("lead", 0, 1000.0)).unwrap();
        std::fs::rename(&tmp, state.join("stopguard-slots-lead.json")).unwrap();
        let (doc, _why, state_word) = slots_memo(&root, "lead", 1000.0, 300.0);
        assert_eq!(state_word, "fresh");
        assert_eq!(doc.expect("replaced doc")["free"], json!(0), "a replaced memo must be answered as it reads now");

        // A deleted memo answers missing, never the doc it held.
        std::fs::remove_file(state.join("stopguard-slots-lead.json")).unwrap();
        let (doc, _why, state_word) = slots_memo(&root, "lead", 1000.0, 300.0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(doc.is_none() && state_word == "missing", "a deleted memo must answer missing, got {state_word}");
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
                "comments": [{"by": "seat-a", "at": 1.0, "text": if i == 1 { "BLOCKED: waits for a word" } else { "plain words" }}],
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
                "room": "proj"
            })
            .to_string(),
        )
        .unwrap();
        let rest_dir = global.join(".state/seat-rest");
        std::fs::create_dir_all(&rest_dir).unwrap();
        std::fs::write(rest_dir.join("bob.json"), b"{not valid json").unwrap();
        std::fs::write(
            global.join(".state/stopguard-slots-bob.json"),
            json!({"v": 1, "seat": "bob", "at": t, "project": "proj", "family": "claude", "running": 0, "effective": 6}).to_string(),
        )
        .unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        let first = custody.outbox_tick(t);
        assert_eq!(first["state"].as_str(), Some("OK"), "one seat's unreadable rest must not abort fleet reading: {first}");
        assert_eq!(first["seat"].as_str(), Some("alice"), "unreadable rest seat must be excluded from refill: {first}");
        assert_eq!(first["refill"]["state"].as_str(), Some("proposed"), "{first}");

        let store_doc: Value = serde_json::from_slice(&std::fs::read(global.join("custody.json")).unwrap()).unwrap();
        // The kept body has the comment that blocks and no plain one; the blocked row is not the one offered.
        let (blocked, plain) = (&store_doc["bodies"]["row"]["task/1"], &store_doc["bodies"]["row"]["task/2"]);
        assert!(blocked["comments"][0]["text"] == "BLOCKED: waits for a word" && plain["title"].is_string() && plain.get("comments").is_none());
        assert!(store_doc["receipts"].as_object().unwrap().values().all(|r| r["payload"]["row_id"] == "task/2"), "{first}");
        let bob_body = &store_doc["bodies"]["seat"]["bob"];
        assert_eq!(bob_body["parked"].as_bool(), Some(true), "bob must be held parked: {bob_body}");
        assert_eq!(bob_body["walled"].as_bool(), Some(false), "unreadable rest must not claim a proven wall: {bob_body}");
        assert!(bob_body["why"].as_str().is_some_and(|w| !w.is_empty()), "why must name the unreadable rest: {bob_body}");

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

    /// The book `Settings::load` names by default (`<root>/chat/.claims.json`, claimsbook's shared place) seeded
    /// with the grants `(resource, holder, task, exp_wall)`, each stamped like `fab work claim` writes one.
    fn seed_claims_book(global: &Path, grants: &[(&str, &str, Option<&str>, f64)]) {
        std::fs::create_dir_all(global.join("chat")).unwrap();
        let mut rows = Map::new();
        rows.insert("_fence".into(), json!(1));
        for (resource, holder, task, exp_wall) in grants {
            let mut grant = json!({
                "holder": holder,
                "session": null,
                "lease": "0123456789abcdef",
                "fence": 1,
                "exp_wall": exp_wall,
                "ts": "2026-12-25T00:00:00Z",
            });
            if let Some(task) = task {
                grant["task"] = json!(task);
            }
            rows.insert((*resource).to_owned(), grant);
        }
        std::fs::write(global.join("chat/.claims.json"), Value::Object(rows).to_string()).unwrap();
    }

    /// One seat's body from a fresh reading over the fixture, through the product's own path (the outbox tick's
    /// reading port), so the test measures what custody answers carry.
    fn seat_body(global: &Path, state_root: PathBuf, chat_dir: PathBuf, now: f64, seat: &str) -> Value {
        let st = Settings::load(global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(global, &domain, &st);
        let tick = custody.outbox_tick(now);
        assert_eq!(tick["state"].as_str(), Some("OK"), "the reading must stand: {tick}");
        let store_doc: Value = serde_json::from_slice(&std::fs::read(global.join("custody.json")).unwrap()).unwrap();
        store_doc["bodies"]["seat"][seat].clone()
    }

    /// danger: refusal: a seat told its execution custody is UNKNOWN while it holds live lanes is handed a stub
    /// where the book answers, and every custody answer (run-next, queue-pull, advisor) stays UNKNOWN forever.
    #[test]
    fn seat_reading_populates_execution_rows_from_live_book_grants() {
        let (dir, global, state_root, chat_dir, t) = seed_outbox_fixture("exec-rows", 1);
        seed_claims_book(
            &global,
            &[
                ("worktree:repo:helper-fleet-demovc-qwen-2-task-15102", "alice", Some("task/25102"), t + 600.0),
                ("worktree:other:someone-else", "bob", None, t + 600.0),
            ],
        );
        let alice = seat_body(&global, state_root, chat_dir, t, "alice");
        let rows = alice["execution_rows"]
            .as_array()
            .unwrap_or_else(|| panic!("a live grant must populate execution_rows, not null: {alice}"));
        assert_eq!(rows.len(), 1, "only alice's own grant is her row: {rows:#?}");
        let row = &rows[0];
        assert_eq!(row["agent"].as_str(), Some("alice"), "{row:#?}");
        assert_eq!(row["row"].as_str(), Some("task/25102"), "{row:#?}");
        assert_eq!(row["lane"].as_str(), Some("helper-fleet-demovc-qwen-2-task-15102"), "{row:#?}");
        assert_eq!(row["running"].as_bool(), Some(true), "{row:#?}");
        assert!(alice["execution_why"].is_null(), "a read book leaves no why: {alice}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_or_absent_claims_book_degrades_execution_rows_to_null_and_a_why() {
        for corrupt in [true, false] {
            let (dir, global, state_root, chat_dir, t) =
                seed_outbox_fixture(if corrupt { "exec-rows-corrupt" } else { "exec-rows-absent" }, 1);
            if corrupt {
                std::fs::create_dir_all(global.join("chat")).unwrap();
                std::fs::write(global.join("chat/.claims.json"), b"{not json").unwrap();
            }
            let alice = seat_body(&global, state_root, chat_dir, t, "alice");
            assert!(alice["execution_rows"].is_null(), "an unread book reads null, never rows: {alice}");
            assert!(
                alice["execution_why"]
                    .as_str()
                    .is_some_and(|w| !w.is_empty()),
                "the why must name the unread book: {alice}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn advisor_refuses_the_rows_the_start_doors_hold() {
        let (dir, global, state_root, chat_dir, t) = seed_outbox_fixture("advisor-hold", 0);
        // The project's authored team names lead-seat its lead, so `no_cure_hold` can name it through the
        // estate's global exactly as the offer judge does.
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        std::fs::write(
            global.join("registry-authored.json"),
            json!({"version": 1, "projects": {"proj": {
                "path": dir.join("repo").to_string_lossy(),
                "team": {"v": 1, "members": [{"seat": "lead-seat", "family": "claude", "role": "lead"}]},
            }}})
            .to_string(),
        )
        .unwrap();
        let comment = |by: &str, text: &str| json!({"by": by, "at": t, "text": text});
        let row = |id: &str, extra: Value| {
            let mut r = json!({"id": id, "project": "proj", "status": "open", "owner": "alice",
                "title": format!("advisor hold {id}"), "priority": "P1", "refs": [], "ts": "2026-12-30T00:00:00Z"});
            for (k, v) in extra.as_object().unwrap() {
                r.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            r
        };
        let rows = [
            // The row's owner ended it: held for every seat the doors offer it to.
            row("task/1", json!({"comments": [comment("alice", "NO CURE. end the row.")]})),
            // The project lead ended it: the hold needs the global to name the lead.
            row("task/2", json!({"comments": [comment("lead-seat", "NO CURE. end the row with this as the reason.")]})),
            // Stood down until tomorrow: the `standdown` field rides the reading already; the advice must ask it.
            row("task/3", json!({"standdown": {"by": "alice", "ts": t, "reason": "waiting on the owner", "until": t + 86400.0}})),
            // The lead's later GO takes its own end back: still OK.
            row("task/4", json!({"comments": [
                comment("lead-seat", "NO CURE. end the row."),
                comment("lead-seat", "GO — the owner asked for it after all."),
            ]})),
            // A bystander's NO CURE has no say over the row: still OK.
            row("task/5", json!({"comments": [comment("seat-bystander", "NO CURE. end the row now")]})),
            // A HOLD: comment mark holds the row for the doors (`row_hold_or_drop`); plain chatter beside it
            // still does not ride the reading.
            row("task/6", json!({"comments": [
                comment("alice", "just chatter about the row"),
                comment("alice", "HOLD: waiting on the owner"),
            ]})),
        ];
        let mut lines = String::new();
        for r in &rows {
            lines.push_str(&r.to_string());
            lines.push('\n');
        }
        let fab_global = dir.join("fab").join("_global");
        std::fs::write(fab_global.join("tasks.jsonl"), lines).unwrap();

        let st = Settings::load(&global).expect("settings load");
        let domain = Domain { state_root, chat_dir };
        let custody = Custody::open(&global, &domain, &st);

        for (id, by) in [("task/1", "alice"), ("task/2", "lead-seat")] {
            let got = custody.advise("alice", id);
            assert_ne!(got["state"].as_str(), Some("OK"), "{by}'s verdict must hold {id}: {got}");
            let why = got["why"].as_str().unwrap_or("");
            assert!(why.contains("ends the row") && why.contains(by), "the hold names who ended it: {got}");
        }
        let down = custody.advise("alice", "task/3");
        assert_ne!(down["state"].as_str(), Some("OK"), "a stood-down row is not OK: {down}");
        assert!(down["why"].as_str().is_some_and(|w| w.contains("stood down")), "the why names the stand-down: {down}");
        let marked = custody.advise("alice", "task/6");
        assert_ne!(marked["state"].as_str(), Some("OK"), "a HOLD:-marked row is not OK: {marked}");
        assert!(marked["why"].as_str().is_some_and(|w| w.contains("hold")), "the why names the mark: {marked}");

        for id in ["task/4", "task/5"] {
            let got = custody.advise("alice", id);
            assert_eq!(got["state"].as_str(), Some("OK"), "{id} must still advise OK: {got}");
        }

        // The kept body carries the verdict comment (the hold's evidence) and no plain one; task/6 keeps its
        // HOLD mark and drops the chatter beside it.
        let store_doc: Value = serde_json::from_slice(&std::fs::read(global.join("custody.json")).unwrap()).unwrap();
        let kept = &store_doc["bodies"]["row"]["task/1"]["comments"];
        assert!(
            kept.as_array().is_some_and(|c| c.iter().any(|m| m["text"] == "NO CURE. end the row.")),
            "the verdict comment rides the reading: {kept}"
        );
        let marked_kept = &store_doc["bodies"]["row"]["task/6"]["comments"];
        assert_eq!(
            marked_kept.as_array().map(Vec::len),
            Some(1),
            "only the HOLD mark rides the reading, the chatter is stripped: {marked_kept}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
