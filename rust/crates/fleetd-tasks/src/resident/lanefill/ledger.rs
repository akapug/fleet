//! The per-seat lane-fill ledger: what it holds on disk, and the cadence the nudges are counted against.

use super::*;
use fleetd_bones::lane_passes::lanefill_seat_state;
use serde_json::{json, Map, Value};



/// How [`startable_now`] says that the seat's standing lanes did not read.
pub(crate) const STANDING_UNREAD: &str = "standing lanes did not read";

pub struct Ledger {
    pub(crate) dir: PathBuf,
    /// The fleet's global directory, whose records [`fleetd_seats::walldoor::wall_state`] reads before any nudge.
    pub(crate) global: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempt { First, Retry, Wait }

pub(super) fn proved_empty(t: &Value) -> bool {
    t["empty"] == true && t.get("trial").is_none() && t.get("unread").is_none() && t.get("retried").is_none()
}

fn retry_ready(t: &Value, rev: &str) -> bool {
    proved_empty(t) && t["retry_rev"] == rev
}

impl Ledger {
    pub fn under(global: &Path) -> Ledger {
        Ledger { dir: global.join(".state").join("lanefill"), global: global.to_owned() }
    }

    /// The fleet's global directory backing this ledger.
    pub fn global(&self) -> &Path {
        &self.global
    }

    pub(crate) fn path(&self, seat: &str) -> PathBuf {
        self.dir.join(format!("{}.json", fleetd_infra::text::slug(seat)))
    }

    pub(crate) fn doc(&self, seat: &str) -> Map<String, Value> {
        fleetd_infra::fs::read_regular(&self.path(seat))
            .ok()
            .and_then(|b| fleetd_infra::json::decode(&b).ok())
            .unwrap_or_default()
    }

    fn write(&self, seat: &str, doc: &Map<String, Value>) {
        let _ = self.try_write(seat, doc);
    }

    pub(crate) fn try_write(&self, seat: &str, doc: &Map<String, Value>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(seat);
        let bytes = Value::Object(doc.clone()).to_string();
        fleetd_infra::fs::replace_atomic(&path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn nudged_at(&self, seat: &str) -> Option<f64> {
        self.doc(seat).get("at").and_then(Value::as_f64)
    }

    pub fn unchanged(&self, seat: &str, state: &Value) -> (u64, bool) {
        let doc = self.doc(seat);
        if doc.get("state") != Some(state) {
            return (0, false);
        }
        let paged = doc.get("paged").is_some_and(|p| !p.is_null() && p != &Value::Bool(false));
        (doc.get("unchanged").and_then(Value::as_u64).unwrap_or(0), paged)
    }

    pub(crate) fn chat_keys(&self, seat: &str) -> Vec<String> {
        self.doc(seat).get("chat_keys").and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
    }

    pub(crate) fn record_nudge(&self, seat: &str, at: f64, rows: &[String], state: &Value, sent: bool, chat_key: Option<&str>) {
        let (count, _) = self.unchanged(seat, state);
        let mut keys = self.chat_keys(seat);
        if let Some(key) = chat_key.filter(|k| !keys.iter().any(|h| h == k)) {
            keys.push(key.to_owned());
            let cut = keys.len().saturating_sub(CHAT_KEYS_KEPT);
            keys.drain(..cut);
        }
        // A changed queue re-arms nudging, not the helpers. Keep their handles until a later Start drops the dead ones.
        let mut doc = self.doc(seat);
        doc.extend(json!({"at": at, "rows": rows, "state": state, "unchanged": count + u64::from(sent), "paged": null, "chat_keys": keys})
            .as_object().expect("an object").clone());
        // An unanswered telling keeps its own clock: telling again is no answer.
        if sent && doc.get("told").is_none() {
            doc.insert("told".into(), json!({"at": at, "running": state[0]}));
        }
        self.write(seat, &doc);
    }

    pub(crate) fn record_page(&self, seat: &str, at: f64) {
        let mut doc = self.doc(seat);
        doc.insert("paged".into(), json!(at));
        if let Some(told) = doc.get_mut("told").and_then(Value::as_object_mut) {
            told.insert("paged".into(), json!(at));
        }
        self.write(seat, &doc);
    }

    pub(crate) fn told(&self, seat: &str) -> Option<Told> {
        let doc = self.doc(seat);
        let told = doc.get("told")?;
        Some(Told { at: told.get("at")?.as_f64()?, running: told.get("running")?.as_i64()?, paged: told.get("paged").is_some() })
    }

    /// The seat answered, or is owed nothing now: the next telling starts a new count.
    pub(crate) fn answered(&self, seat: &str) {
        let mut doc = self.doc(seat);
        for key in ["told", "state", "unchanged", "paged"] {
            doc.remove(key);
        }
        self.write(seat, &doc);
    }

    /// The helpers this seat's Starts launched, oldest first. One helper is written as the bare object releases before
    /// multi-helper look support wrote, so each side of a release or a rollback reads the other's live handle.
    pub fn started(&self, seat: &str) -> Vec<Started> {
        started_from_doc(&self.doc(seat))
    }

    /// Write the helpers that run, and what `more` adds. Err: it is not on disk, so a restart could not know them.
    pub(crate) fn record_started(&self, seat: &str, helpers: &[Started], more: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
        let mut doc = self.doc(seat);
        more(&mut doc);
        self.write_started(seat, helpers, doc)
    }

    /// Recheck the permission on disk and spend it in the same write as the pending
    /// handle. Even an interrupted or refused launch cannot spend it again.
    pub(super) fn reserve_retry(&self, seat: &str, helpers: &[Started]) -> Result<(), String> {
        let helper = helpers.last().ok_or("missing retry")?;
        let mut doc = self.doc(seat);
        if started_from_doc(&doc).iter().any(|h| h.row == helper.row) {
            return Err("another helper has this row".into());
        }
        let t = doc.get_mut("tried").and_then(|rows| rows.get_mut(&helper.row))
            .filter(|t| retry_ready(t, &helper.rev)).ok_or("retry no longer ready")?;
        *t = json!({"rev": helper.rev, "at": helper.at, "retried": true});
        self.write_started(seat, helpers, doc)
    }

    fn write_started(&self, seat: &str, helpers: &[Started], mut doc: Map<String, Value>) -> Result<(), String> {
        let line = |h: &Started| json!({"row": h.row, "at": h.at, "handle": h.handle, "rev": h.rev});
        match helpers {
            [] => doc.remove("started"),
            [only] => doc.insert("started".into(), line(only)),
            many => doc.insert("started".into(), many.iter().map(line).collect()),
        };
        self.try_write(seat, &doc)
    }

    /// A retry belongs to the exact sample that proved it safe. A later own comment can
    /// invalidate that permission, but cannot reset the one-retry budget (`unmoved`).
    pub(super) fn attempt(&self, seat: &str, id: &str, row: &LaneFillRow, standing: &StandingLanes) -> Attempt {
        let doc = self.doc(seat);
        let Some(t) = doc.get("tried").and_then(|rows| rows.get(id)) else { return Attempt::First };
        let Some(rev) = row.revs.get(id) else { return Attempt::Wait };
        let Some(was) = t["rev"].as_str() else { return Attempt::Wait };
        if !unmoved(was, rev) {
            return Attempt::First;
        }
        if row.headless_helpers && row.headless_per_look > 1 && row.far.is_none()
            && row.startable.iter().flatten().any(|r| r == id)
            && standing.empty_lane(id)
            && retry_ready(t, rev)
        {
            return Attempt::Retry;
        }
        Attempt::Wait
    }

    /// When lane-fill last started a helper of this seat on `row`, as far back as its ledger keeps; None: it never did.
    /// A helper that still runs, or a line with no time, reads as never past ([`f64::INFINITY`]).
    pub fn ran_on(&self, seat: &str, row: &str) -> Option<f64> {
        let doc = self.doc(seat);
        if started_from_doc(&doc).iter().any(|h| h.row == row) {
            return Some(f64::INFINITY);
        }
        doc.get("tried")?.get(row).map(|t| t.get("at").and_then(Value::as_f64).unwrap_or(f64::INFINITY))
    }

    /// When the last helper of `seat` on `row` was started, where it was a trial (`super::blockend`) that ended with nothing moved.
    pub(crate) fn trial_left_nothing(&self, seat: &str, row: &str) -> Option<f64> {
        let doc = self.doc(seat);
        let tried = doc.get("tried")?.get(row)?;
        (tried.get("trial") == Some(&Value::Bool(true)) && tried.get("empty") == Some(&Value::Bool(true))).then(|| tried.get("at")?.as_f64()).flatten()
    }

    /// Whether the last helper of `seat` on `row` was a trial.
    pub(crate) fn tried_a_trial(&self, seat: &str, row: &str) -> bool {
        self.doc(seat).get("tried").and_then(|t| t.get(row)?.get("trial")).is_some_and(|t| *t == Value::Bool(true))
    }

    /// What the ledger keeps of the starts on `row`: `{at, empty}` of the last one, and `rest`, the revision it rests at.
    pub(crate) fn ran(&self, seat: &str, row: &str) -> Option<Value> {
        self.doc(seat).get("ran")?.get(row).cloned()
    }

    /// Whether `row` rests at this revision. 0 in `lanefill.rest_after_empty` turns resting off for resting rows too.
    pub(crate) fn rests(&self, seat: &str, row: &str, rev: Option<&String>) -> bool {
        if super::values_arc(&self.global).get(REST_KEY).and_then(Value::as_u64) == Some(0) {
            return false;
        }
        let rest = self.ran(seat, row).and_then(|r| r.get("rest")?.as_str().map(str::to_owned));
        rest.zip(rev).is_some_and(|(was, rev)| unmoved(&was, rev))
    }

    pub(crate) fn record_rest(&self, seat: &str, row: &str, rest: Value) -> Result<(), String> {
        let mut doc = self.doc(seat);
        keep(&mut doc, "ran", row, rest);
        self.try_write(seat, &doc)
    }

    pub fn standing_lanes_checked(
        &self,
        seat: &str,
        only_rows: Option<&[String]>,
        helpers: Option<&Helpers>,
        lane_state: Option<&LaneState>,
    ) -> Result<StandingLanes, String> {
        self.standing_lanes_with_owners(seat, only_rows, helpers, None, lane_state)
    }

    /// [`Self::standing_lanes_checked`] with an explicit [`HelperOwners`] reader (e.g. front's planner-backed census).
    pub fn standing_lanes_with_owners(
        &self,
        seat: &str,
        only_rows: Option<&[String]>,
        helpers: Option<&Helpers>,
        active_helpers: Option<&HelperOwners>,
        lane_state: Option<&LaneState>,
    ) -> Result<StandingLanes, String> {
        with_pass(|pass| {
            let now = crate::clock::now();
            let rows = pass.grants(&self.global)?;
            let filter: Option<BTreeSet<&str>> = only_rows.map(|r| r.iter().map(String::as_str).collect());
            let mut out = StandingLanes::default();
            let mut active = pass.active(&self.global, seat, now, active_helpers)?;
            if let Some(read) = helpers {
                for id in pass.helpers(seat, read)? {
                    active.entry(id).or_insert_with(|| format!("headless helper of {seat}"));
                }
            }
            // Seed `standing.living` with the combined set so `grant_landed_sha` sees both headless and in-agent helpers.
            pass.standing.living.insert(seat.to_ascii_lowercase(), Ok(active.keys().cloned().collect()));
            for (id, who) in active {
                if filter.as_ref().is_none_or(|want| want.contains(id.as_str())) {
                    out.active.insert(id, who);
                }
            }
            for (resource, val) in rows.iter() {
                if resource == crate::custody::FENCE {
                    continue;
                }
                let Some(grant) = val.as_object() else { continue };
                if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
                    continue;
                }
                if !grant.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                    continue;
                }
                let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
                let repo = grant.get("repo").and_then(Value::as_str);
                let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
                for id in crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
                    if let Some(want) = &filter {
                        if !want.contains(id.as_str()) {
                            continue;
                        }
                    }
                    match grant_landed_status(&self.global, now, &id, lane, seat, repo, grant_room(grant), helpers, lane_state, grant_ts, &mut pass.standing) {
                        GrantStatus::Released(sha) => {
                            let landed = out.landed.entry(id).or_default();
                            let item = LandedLane { lane: lane.to_owned(), sha };
                            if !landed.contains(&item) {
                                landed.push(item);
                            }
                        }
                        GrantStatus::Settling { sha, until_s } => {
                            let lanes = out.blocking.entry(id.clone()).or_default();
                            let already_blocked = lanes.iter().any(|l| l == lane)
                                && !out.settling.get(&id).is_some_and(|s| s.iter().any(|x| x.lane == lane));
                            if !lanes.iter().any(|l| l == lane) {
                                lanes.push(lane.to_owned());
                            }
                            if !already_blocked {
                                let settling = out.settling.entry(id).or_default();
                                let item = SettlingLane { lane: lane.to_owned(), sha, until_s };
                                if !settling.iter().any(|s| s.lane == item.lane) {
                                    settling.push(item);
                                }
                            }
                        }
                        GrantStatus::Blocked => {
                            if let Some(left) = left_lane(&self.global, now, &id, lane, seat, grant, helpers, lane_state, &mut pass.standing) {
                                // The next helper goes on in the row's own lane; a quiet second try (`-b`) is never resumed as the row's lane.
                                if fleetd_infra::taskid::first_try(lane) == lane {
                                    out.left.insert(id, left);
                                }
                                continue;
                            }
                            let lanes = out.blocking.entry(id.clone()).or_default();
                            if !lanes.iter().any(|l| l == lane) {
                                lanes.push(lane.to_owned());
                            }
                            if let Some(settling) = out.settling.get_mut(&id) {
                                settling.retain(|s| s.lane != lane);
                            }
                        }
                    }
                }
            }
            let living = pass.standing.living(&self.global, seat, now, helpers)?.clone();
            for id in living {
                if let Some(want) = &filter {
                    if !want.contains(id.as_str()) {
                        continue;
                    }
                }
                out.landed.remove(&id);
                out.settling.remove(&id);
                out.left.remove(&id);
                let lanes = out.blocking.entry(id).or_default();
                if lanes.is_empty() {
                    lanes.push("living helper".to_owned());
                }
            }
            for lanes in out.blocking.values_mut() {
                lanes.sort();
            }
            for settling in out.settling.values_mut() {
                settling.sort_by(|a, b| a.lane.cmp(&b.lane).then_with(|| a.until_s.cmp(&b.until_s)).then_with(|| a.sha.cmp(&b.sha)));
            }
            for landed in out.landed.values_mut() {
                landed.sort_by(|a, b| a.lane.cmp(&b.lane).then_with(|| a.sha.cmp(&b.sha)));
            }
            Ok(out)
        })
    }

    pub(crate) fn standing_lane_repos(&self, seat: &str, now: f64) -> Result<BTreeMap<String, Vec<(String, String)>>, String> {
        let rows = with_pass(|pass| pass.grants(&self.global))?;
        let mut by_task: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (resource, val) in rows.iter() {
            if resource == crate::custody::FENCE {
                continue;
            }
            let Some(grant) = val.as_object() else { continue };
            if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
                continue;
            }
            if !grant.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                continue;
            }
            let (Some(lane), Some(repo)) = (
                crate::custody::worktree_lane(resource),
                grant.get("repo").and_then(Value::as_str).filter(|r| !r.is_empty()),
            ) else {
                continue;
            };
            for id in crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
                let lanes = by_task.entry(id).or_default();
                if !lanes.iter().any(|(l, _)| l == lane) {
                    lanes.push((lane.to_owned(), repo.to_owned()));
                }
            }
        }
        for lanes in by_task.values_mut() {
            lanes.sort();
        }
        Ok(by_task)
    }

    /// Forget the lane-left ledger's lanes `keep` does not name: a released lane, or one whose row left the queue,
    /// starts its next left episode on its own clock. Err: the write did not land.
    pub(crate) fn lane_left_prune(&self, seat: &str, keep: &BTreeSet<String>) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let Some(left) = doc.get("lane_left").and_then(Value::as_object).cloned() else { return Ok(()) };
        if left.keys().all(|lane| keep.contains(lane)) {
            return Ok(());
        }
        let kept: Map<String, Value> = left.into_iter().filter(|(lane, _)| keep.contains(lane)).collect();
        doc.insert("lane_left".into(), Value::Object(kept));
        self.try_write(seat, &doc)
    }

    /// Whether `lane`'s left state is due its tell of `tip` at `now`: the lane's first sight is kept (written when
    /// new, the oldest dropped past [`LANE_LEFT_KEPT`]), a tip already told is never due again, and `tell_s` seconds
    /// must have passed since the first sight. Err: the ledger did not write.
    pub(crate) fn lane_left_due(&self, seat: &str, lane: &str, tip: &str, now: f64, tell_s: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut left = doc.get("lane_left").and_then(Value::as_object).cloned().unwrap_or_default();
        let fresh = !left.contains_key(lane);
        let entry = left.entry(lane.to_owned()).or_insert_with(|| json!({"first": now, "told": {}}));
        if entry.get("first").and_then(Value::as_f64).is_none() {
            if let Some(e) = entry.as_object_mut() {
                e.insert("first".into(), json!(now));
            }
        }
        let first = entry.get("first").and_then(Value::as_f64).unwrap_or(now);
        let told = entry.get("told").and_then(Value::as_object).is_some_and(|t| t.contains_key(tip));
        if !fresh {
            return Ok(!told && now - first >= tell_s);
        }
        while left.len() > LANE_LEFT_KEPT {
            let at = |v: &Value| v.get("first").and_then(Value::as_f64).unwrap_or(0.0);
            let Some(oldest) = left.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(lane, _)| lane.clone()) else { break };
            left.remove(&oldest);
        }
        doc.insert("lane_left".into(), Value::Object(left));
        self.try_write(seat, &doc)?;
        Ok(!told && now - first >= tell_s)
    }

    /// The tell for `lane`'s `tip` landed or the door already held it: that tip is never due again (the oldest told
    /// tips dropped past [`LANE_LEFT_TIPS`]). Err: the ledger did not write.
    pub(crate) fn lane_left_mark(&self, seat: &str, lane: &str, tip: &str, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut left = doc.get("lane_left").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = left.entry(lane.to_owned()).or_insert_with(|| json!({"first": now, "told": {}}));
        let mut told = entry.get("told").and_then(Value::as_object).cloned().unwrap_or_default();
        told.insert(tip.to_owned(), json!(now));
        while told.len() > LANE_LEFT_TIPS {
            let at = |v: &Value| v.as_f64().unwrap_or(0.0);
            let Some(oldest) = told.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(tip, _)| tip.clone()) else { break };
            told.remove(&oldest);
        }
        if let Some(e) = entry.as_object_mut() {
            e.insert("told".into(), Value::Object(told));
        }
        doc.insert("lane_left".into(), Value::Object(left));
        self.try_write(seat, &doc)
    }

    /// Whether `row` is due its passed-over tell at `now`: named once, then again only when it still stands after
    /// [`PASSED_OVER_RETOLD_S`]. The first sight is kept so a row that never got told is still due; a row told inside
    /// the day is not due again however often looked at. Err: the ledger did not write.
    pub(crate) fn passed_over_due(&self, seat: &str, row: &str, now: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut over = doc.get("passed_over").and_then(Value::as_object).cloned().unwrap_or_default();
        let fresh = !over.contains_key(row);
        let entry = over.entry(row.to_owned()).or_insert_with(|| json!({"first": now}));
        if entry.get("first").and_then(Value::as_f64).is_none() {
            if let Some(e) = entry.as_object_mut() {
                e.insert("first".into(), json!(now));
            }
        }
        let told = entry.get("told").and_then(Value::as_f64).unwrap_or(0.0);
        let due = told == 0.0 || now - told >= PASSED_OVER_RETOLD_S;
        if fresh {
            doc.insert("passed_over".into(), Value::Object(over));
            self.try_write(seat, &doc)?;
        }
        Ok(due)
    }

    /// Whether `row` is due its tell to a seat on another computer at `now`: named once, then again only when its
    /// revision moved or after `tell_s`. Err: the ledger did not write.
    pub(crate) fn far_due(&self, seat: &str, row: &str, rev: Option<&str>, now: f64, tell_s: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut told = doc.get("far_told").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = told.entry(row.to_owned()).or_insert_with(|| json!({"at": 0.0}));
        let at = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let moved = rev.is_some_and(|rev| entry.get("rev").and_then(Value::as_str).is_none_or(|was| was != rev));
        let due = at == 0.0 || moved || now - at >= tell_s;
        if due {
            doc.insert("far_told".into(), Value::Object(told));
            self.try_write(seat, &doc)?;
        }
        Ok(due)
    }

    /// The tell of `row` to a seat on another computer landed: when, and at which revision. Err: the ledger did not write.
    pub(crate) fn far_mark(&self, seat: &str, row: &str, rev: Option<&str>, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut told = doc.get("far_told").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = told.entry(row.to_owned()).or_insert_with(|| json!({}));
        if let Some(e) = entry.as_object_mut() {
            e.insert("at".into(), json!(now));
            if let Some(rev) = rev {
                e.insert("rev".into(), json!(rev));
            }
        }
        doc.insert("far_told".into(), Value::Object(told));
        self.try_write(seat, &doc)
    }

    /// When `row` was last told to a seat on another computer, or None when it never was.
    pub(crate) fn far_told(&self, seat: &str, row: &str) -> Option<f64> {
        self.doc(seat)
            .get("far_told")?
            .get(row)?
            .get("at")?
            .as_f64()
            .filter(|at| *at > 0.0)
    }

    /// The passed-over tell for `row` landed or the door already held it: it is not due again until a day passes.
    /// Err: the ledger did not write.
    pub(crate) fn passed_over_mark(&self, seat: &str, row: &str, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut over = doc.get("passed_over").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = over.entry(row.to_owned()).or_insert_with(|| json!({"first": now}));
        if let Some(e) = entry.as_object_mut() {
            e.insert("told".into(), json!(now));
        }
        doc.insert("passed_over".into(), Value::Object(over));
        self.try_write(seat, &doc)
    }

    /// Those of `rows` a helper may start on: no helper runs on them (ledger, headless, in-agent brief, or in-flight),
    /// no live lane of `seat` stands for them, they moved or earned one retry, and do not rest.
    pub(crate) fn fresh(&self, seat: &str, rows: &[String], row: &LaneFillRow, running: &[Started], standing: &StandingLanes) -> Vec<String> {
        rows.iter()
            .filter(|id| {
                !running.iter().any(|h| h.row == **id)
                    && !standing.active.contains_key(*id)
                    && !standing.blocking.contains_key(*id)
                    && self.attempt(seat, id, row, standing) != Attempt::Wait
                    && !self.rests(seat, id, row.revs.get(*id))
            })
            .cloned()
            .collect()
    }

    pub(crate) fn could_start(&self, seat: &str, row: &LaneFillRow, standing: &StandingLanes) -> usize {
        let running = self.started(seat);
        let fresh = |rows: &[String]| self.fresh(seat, rows, row, &running, standing).len();
        // A seat whose sample names no startable rows: only the named ones can be judged.
        row.startable.as_deref().map_or_else(|| row.queued_n.saturating_sub(row.rows.len() - fresh(&row.rows)), fresh)
    }

    /// The seat's rows that stand as their last helper left them, each (row, that helper's start, why it waits, whether that
    /// is a reading still owed). A row whose helper runs is not one.
    pub(crate) fn waits(&self, seat: &str, row: &LaneFillRow) -> Vec<(String, f64, String, bool)> {
        let doc = self.doc(seat);
        let running = self.started(seat);
        let resting = doc.get("ran").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, ran)| {
            let why = if ran.get("looked") == Some(&Value::Bool(true)) {
                "on main, and a helper that looked named nothing missing: its lead closes it or says what is".to_owned()
            } else {
                format!("{} helpers in a row brought nothing to main", ran.get("empty")?)
            };
            self.rests(seat, id, row.revs.get(id)).then(|| (id.clone(), 0.0, why, false))
        });
        doc.get("tried").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, tried)| {
            let (was, now) = (tried.get("rev")?.as_str()?, row.revs.get(id)?);
            if !unmoved(was, now) || retry_ready(tried, now) || running.iter().any(|h| h.row == *id) || self.rests(seat, id, Some(now)) {
                return None;
            }
            let unread = tried.get("unread").and_then(Value::as_str);
            let mut why = unread.map_or_else(
                || if was == now || !was.contains('/') { "last helper left nothing".to_owned() } else { "last helper only commented".to_owned() },
                |why| format!("whether its last helper left work did not read ({why})"));
            if tried["retried"] == true {
                why = if tried["empty"] == true || unread.is_some() {
                    format!("second attempt stopped: {why}")
                } else {
                    "second launch refused or interrupted".to_owned()
                };
            }
            Some((id.clone(), tried.get("at").and_then(Value::as_f64).unwrap_or(0.0), why, unread.is_some()))
        }).chain(resting).collect()
    }

    /// When refilling stopped for the seat's empty helpers and when it went on, the last [`STOPS_KEPT`] times: `held` alone is
    /// gone with the next launch, so nobody could count the hours a stop cost.
    pub(crate) fn record_stop(&self, seat: &str, at: f64, stopped: bool) {
        let doc = self.doc(seat);
        let mut stops = doc.get("stops").and_then(Value::as_array).cloned().unwrap_or_default();
        match (stops.last_mut().filter(|s| s["until"].is_null()), stopped) {
            (None, true) => stops.push(json!({"at": at, "until": null})),
            (Some(open), false) => open["until"] = json!(at),
            _ => return,
        }
        stops.drain(..stops.len().saturating_sub(STOPS_KEPT));
        let mut doc = Map::clone(&doc);
        doc.insert("stops".into(), Value::Array(stops));
        self.write(seat, &doc);
    }

    /// Why nothing starts for the seat, kept until something does.
    pub(crate) fn record_held(&self, seat: &str, at: f64, why: &str) {
        let mut doc = self.doc(seat);
        if doc.get("held").and_then(|h| h.get("why")).and_then(Value::as_str) != Some(why) {
            doc.insert("held".into(), json!({"at": at, "why": why}));
            self.write(seat, &doc);
        }
    }

    /// Why nothing starts for `seat` in the ledger (`record_held`), if any; cleared when a helper launches.
    pub(crate) fn held_why(&self, seat: &str) -> Option<String> {
        self.doc(seat)
            .get("held")?
            .get("why")?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    /// The active 10-minute `[fleet hand]` hold written by `rules/lead_hand.ts` for `seat`'s current session, if any.
    pub(crate) fn read_hand_hold(&self, seat: &str, now: f64) -> Option<HandHold> {
        let vals = super::values_arc(&self.global);
        let mut sids: Vec<String> = Vec::new();
        let memo_path = crate::lane_census::slots_memo_path(&self.global, &vals, seat);
        if let Ok(bytes) = fleetd_infra::filecache::read_bounded(&memo_path, 65536) {
            if let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) {
                if let Some(sid) = doc.pointer("/subagents/session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    sids.push(sid.to_owned());
                }
            }
        }
        let records_dir = self.global.join("fleetd-front/seats");
        if let Ok(Some(rec)) = fleetd_seats::record::record_read_in_dir(&records_dir, seat) {
            if let Some(sid) = rec.get("session").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if !sids.iter().any(|s| s == sid) {
                    sids.push(sid.to_owned());
                }
            }
        }
        let dir = self.global.join(".state/hooks/session-state/lead-hand");
        let mut best: Option<HandHold> = None;
        for sid in sids {
            let safe: String = sid
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
                .collect();
            let path = dir.join(format!("{safe}.json"));
            let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 65536) else { continue };
            let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { continue };
            let Some(state) = doc.get("state").and_then(Value::as_object) else { continue };
            if !state.get("seat").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(seat)) {
                continue;
            }
            let Some(hold) = state.get("hold").and_then(Value::as_object) else { continue };
            let Some(at) = hold.get("at").and_then(Value::as_f64).filter(|n| n.is_finite()) else { continue };
            let raw_until = hold.get("until").and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(at + HAND_HOLD_S);
            let until = raw_until.min(at + HAND_HOLD_S);
            if at > now + 60.0 || now >= until {
                continue;
            }
            let list = |k: &str| -> Vec<String> {
                hold.get(k)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            };
            let (asks, rows) = (list("asks"), list("rows"));
            if asks.is_empty() && rows.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|prev| at > prev.at) {
                best = Some(HandHold { at, until, asks, rows });
            }
        }
        best
    }

    /// If an `[ACT]` or P0/P1 order addressed to `seat` and named in its `[fleet hand]` hint still waits inside its
    /// 10-minute window, returns the instant `until` that one free place is kept for the seat's own hand.
    pub(crate) fn hand_hold(
        &self,
        seat: &str,
        row: Option<&LaneFillRow>,
        running: &[Started],
        standing: Option<&StandingLanes>,
        now: f64,
    ) -> Option<f64> {
        let hold = self.read_hand_hold(seat, now)?;
        if !hold.asks.is_empty() {
            let open = with_pass(|pass| pass.fresh_acts(&self.global, seat, now));
            if hold.asks.iter().any(|id| open.contains(id)) {
                return Some(hold.until);
            }
        }
        if !hold.rows.is_empty() {
            if let Some(r) = row {
                let in_queue = |id: &str| {
                    r.rows.iter().any(|x| x == id)
                        || r.startable.as_ref().is_some_and(|s| s.iter().any(|x| x == id))
                };
                let worked = |id: &str| {
                    running.iter().any(|h| h.row == id)
                        || standing.is_some_and(|s| s.active.contains_key(id) || s.blocking.contains_key(id))
                };
                if hold.rows.iter().any(|id| in_queue(id) && !worked(id)) {
                    return Some(hold.until);
                }
            }
        }
        None
    }
}

/// Put `row`'s entry into the map `key` of the ledger, the oldest by `at` dropped past [`TRIED_KEPT`].
pub(crate) fn keep(doc: &mut Map<String, Value>, key: &str, row: &str, entry: Value) {
    let mut kept = doc.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    kept.insert(row.to_owned(), entry);
    while kept.len() > TRIED_KEPT {
        let at = |v: &Value| v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let Some(oldest) = kept.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(row, _)| row.clone()) else { break };
        kept.remove(&oldest);
    }
    doc.insert(key.to_owned(), Value::Object(kept));
}

/// A launch that took: the cadence moves with it, the seat is being filled, and its row waits for a change. `empty`: the
/// starts on the row in a row before this one that brought nothing. `trial`: time alone ended the row's block (`super::blockend`).
/// `look`: what the row asked ([`asked_of`]) when its helper was told that it is on main.
pub(super) fn launched(doc: &mut Map<String, Value>, helper: &Started, attempt: Option<Attempt>, empty: u64, trial: bool, look: Option<&str>) {
    doc.insert("at".into(), json!(helper.at));
    let said = |mut entry: Value| {
        if trial {
            entry["trial"] = json!(true);
        }
        entry
    };
    let mut ran = said(json!({"at": helper.at, "empty": empty}));
    if let Some(look) = look {
        ran["look"] = json!(look);
    }
    keep(doc, "ran", &helper.row, ran);
    doc.remove("held");
    doc.remove("told");
    let Some(attempt) = attempt else { return };
    doc.insert("filled_at".into(), json!(helper.at));
    let mut entry = said(json!({"rev": helper.rev, "at": helper.at}));
    if attempt == Attempt::Retry {
        entry["retried"] = json!(true);
    }
    keep(doc, "tried", &helper.row, entry);
}

pub(crate) fn seat_state(running: Option<i64>, queued_set: Option<&str>, rows: &[String]) -> Value {
    lanefill_seat_state(running, queued_set, rows)
}
