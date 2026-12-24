//! Write bandwidth is a flow, unlike free bytes. Compare counters on one boot and device,
//! using node uptime for intervals and the scheduler clock only for freshness.
//!
//! `placement.write_budget_pct` is the fraction of sustained speed available for concurrent
//! reservations (0: measure only). `write_window_ms` is the minimum span between samples,
//! `write_busy_pct` the minimum busy and write time over that span. `write_fresh_ms` bounds
//! gaps and device age. `write_unknown_bps` substitutes for missing/stale device evidence;
//! `write_cold_bps` charges unobserved jobs. Above `write_writer_bps`, free bandwidth wins
//! within a placement tier. Peaks age out at `write_history_ms`, capped at `write_max_kinds`.
//! A kind whose measured peak is under `write_writer_bps` hardly writes: it is judged by the I/O stall bar
//! `write_light_io_max_pct` where that is above the shared one; a kind with no measured peak keeps the shared one.
//! All keys use the `placement.` namespace; the live settings override startup policy.
use crate::{
    compiler_use::KindKey,
    engine::JobEngine,
    store::{NodeRecord, StoreSnapshot},
    FabConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSample {
    pub device: String,
    pub boot: String,
    pub time_ms: u64,
    pub sectors: u64,
    pub busy_ms: u64,
    pub write_ms: u64,
    pub trim: Option<bool>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSample {
    pub device: String,
    pub boot: String,
    pub time_ms: u64,
    pub bytes: u64,
}

const BOOK: &str = "disk_write_rates";
pub(crate) const SAMPLE: &str = "write_sample";
pub(crate) const CLAIM: &str = "write_reserved_bps";
const SPEED: &str = "disk_speed";
const DEVICE: &str = "hot_io";

/// The I/O stall bar (full avg60, percent) of a kind that hardly writes.
pub(crate) const LIGHT_IO: &str = "placement.write_light_io_max_pct";
/// A chosen start, not a measured limit: above a slow disk's ordinary stall, below one that has all its tasks waiting most of the time.
const DEFAULT_LIGHT_IO_MAX_PCT: f64 = 40.0;

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    budget_pct: u64,
    busy_pct: u64,
    window_ms: u64,
    fresh_ms: u64,
    history_ms: u64,
    max_kinds: usize,
    cold_bps: u64,
    unknown_bps: u64,
    writer_bps: u64,
    light_io_pct: f64,
}

pub(crate) fn validate(key: &str, value: &Value) -> Result<(), String> {
    let valid = match key {
        "placement.write_budget_pct" => value.as_u64().is_some_and(|v| v <= 100),
        "placement.write_busy_pct" => value.as_u64().is_some_and(|v| (1..=100).contains(&v)),
        "placement.write_window_ms"
        | "placement.write_fresh_ms"
        | "placement.write_history_ms"
        | "placement.write_max_kinds"
        | "placement.write_cold_bps"
        | "placement.write_unknown_bps"
        | "placement.write_writer_bps" => value.as_u64().is_some_and(|v| v > 0),
        LIGHT_IO => {
            return if value.as_f64().is_some_and(|v| (0.0..=100.0).contains(&v)) { Ok(()) } else { Err(format!("{key} must be 0..=100 (0: one bar for every kind)")) };
        }
        _ => return Err(format!("unknown write policy {key}")),
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid {key}: use positive whole numbers, percentages at most 100 (write_budget_pct 0 disables admission)"))
    }
}

fn rate(bytes: u128, ms: u64) -> u64 {
    u64::try_from((bytes * 1000).div_ceil(u128::from(ms))).unwrap_or(u64::MAX)
}
fn fresh(row: &Value, now: u64, age: u64) -> Option<u64> {
    (now.checked_sub(row["at_ms"].as_u64()?)? <= age).then(|| row["bps"].as_u64())?
}
fn key(kind: &KindKey) -> String {
    json!([kind.project, kind.repo, kind.kind]).to_string()
}

impl Policy {
    pub(crate) fn read(config: &FabConfig, snap: &StoreSnapshot) -> Self {
        let get = |k: &str, default| {
            snap.settings
                .get(k)
                .or_else(|| config.extra.get(k))
                .filter(|v| validate(k, v).is_ok())
                .and_then(Value::as_u64)
                .unwrap_or(default)
        };
        Self {
            // Opt in once passive observations have accumulated. Zero preserves CPU/PSI-only placement.
            budget_pct: get("placement.write_budget_pct", 0),
            busy_pct: get("placement.write_busy_pct", 80),
            window_ms: get("placement.write_window_ms", 30_000),
            fresh_ms: get("placement.write_fresh_ms", 900_000),
            history_ms: get("placement.write_history_ms", 86_400_000),
            max_kinds: usize::try_from(get("placement.write_max_kinds", 1024))
                .unwrap_or(usize::MAX),
            cold_bps: get("placement.write_cold_bps", 1_000_000),
            unknown_bps: get("placement.write_unknown_bps", 6_000_000),
            writer_bps: get("placement.write_writer_bps", 2_000_000),
            light_io_pct: snap.settings.get(LIGHT_IO).or_else(|| config.extra.get(LIGHT_IO))
                .filter(|v| validate(LIGHT_IO, v).is_ok()).and_then(Value::as_f64).unwrap_or(DEFAULT_LIGHT_IO_MAX_PCT),
        }
    }

    pub(crate) fn device(self, node: &mut NodeRecord, sample: Option<&DeviceSample>, now: u64) {
        let Some(cur) = sample else {
            node.extra.remove(DEVICE);
            node.extra.remove(SPEED);
            node.extra.remove("disk_trim");
            return;
        };
        node.extra.insert("disk_trim".into(), json!(cur.trim));
        let previous = node
            .extra
            .get(DEVICE)
            .and_then(|v| serde_json::from_value::<DeviceSample>(v.clone()).ok());
        if let Some(old) = previous.filter(|s| {
            s.boot == cur.boot
                && s.device == cur.device
                && s.time_ms <= cur.time_ms
                && s.sectors <= cur.sectors
                && s.busy_ms <= cur.busy_ms
                && s.write_ms <= cur.write_ms
        }) {
            let dt = cur.time_ms - old.time_ms;
            if dt < self.window_ms {
                return;
            }
            // Aggregate time handling writes can exceed wall time at queue depth > 1.
            // Require both counters: a device busy with reads plus a single incidental
            // write would otherwise teach a near-zero write budget and starve its queue.
            let busy = (cur.busy_ms - old.busy_ms).min(cur.write_ms - old.write_ms);
            // Linux block stats use 512-byte sectors regardless of logical block size. Idle and read-only
            // windows cannot establish write speed and must not refresh the age of a previous estimate.
            if dt <= self.fresh_ms
                && cur.sectors > old.sectors
                && u128::from(busy) * 100 >= u128::from(dt) * u128::from(self.busy_pct)
            {
                let bps = rate(u128::from(cur.sectors - old.sectors) * 512, dt);
                node.extra.insert(SPEED.into(), json!({"bps":bps, "at_ms":now, "window_ms":dt, "busy_ms":busy, "device":cur.device}));
            }
        } else {
            node.extra.remove(SPEED);
        }
        node.extra.insert(DEVICE.into(), json!(cur));
    }

    // One peak per kind, expiring from its own measurement (not extended by a quieter sample).
    fn learn(
        self,
        extra: &mut std::collections::BTreeMap<String, Value>,
        k: String,
        row: Value,
        now: u64,
    ) {
        let Some(bps) = fresh(&row, now, self.history_ms) else {
            return;
        };
        let Some(book) = extra
            .entry(BOOK.into())
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            return;
        };
        if book.get(&k).is_some_and(|r| {
            fresh(r, now, self.history_ms).is_some_and(|b| {
                b > bps || (b == bps && r["at_ms"].as_u64() >= row["at_ms"].as_u64())
            })
        }) {
            return;
        }
        book.insert(k, row);
        while book.len() > self.max_kinds {
            let Some(oldest) = book
                .iter()
                .min_by_key(|(_, r)| r["at_ms"].as_u64())
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            book.remove(&oldest);
        }
    }

    // SQLite preserves attempt reports, not snapshot.extra. Rebuild the bounded lookup once, not at each placement.
    pub(crate) fn restore(self, snap: &mut StoreSnapshot, now: u64) {
        snap.extra.remove(BOOK);
        for a in snap.attempts.values() {
            let Some(row) = a
                .extra
                .get(SAMPLE)
                .filter(|r| fresh(r, now, self.history_ms).is_some())
            else {
                continue;
            };
            let Some(job) = snap.jobs.get(&a.job_id) else {
                continue;
            };
            self.learn(
                &mut snap.extra,
                key(&JobEngine::kind_key(job)),
                row.clone(),
                now,
            );
        }
    }

    pub(crate) fn observe(
        self,
        snap: &mut StoreSnapshot,
        job_id: &str,
        att_id: &str,
        cur: &AttemptSample,
        now: u64,
    ) -> bool {
        let Some(job) = snap
            .jobs
            .get(job_id)
            .filter(|j| j.current_attempt_id.as_deref() == Some(att_id) && j.state.is_live())
        else {
            return false;
        };
        let Some(att) = snap
            .attempts
            .get_mut(att_id)
            .filter(|a| a.job_id == job_id && Some(&a.host) == job.assigned_host.as_ref())
        else {
            return false;
        };
        let Some(dev) = snap.nodes.get(&att.host).and_then(|n| n.extra.get(DEVICE)) else {
            return false;
        };
        if dev["boot"] != cur.boot || dev["device"] != cur.device {
            return false;
        }
        let old = att
            .extra
            .get("write_io")
            .and_then(|v| serde_json::from_value::<AttemptSample>(v.clone()).ok());
        let prior = old.filter(|p| {
            p.boot == cur.boot
                && p.device == cur.device
                && p.bytes <= cur.bytes
                && p.time_ms <= cur.time_ms
        });
        if prior
            .as_ref()
            .is_some_and(|p| cur.time_ms - p.time_ms < self.window_ms)
        {
            return false;
        }
        att.extra.insert("write_io".into(), json!(cur));
        let Some(p) = prior else { return true };
        let dt = cur.time_ms - p.time_ms;
        if dt > self.fresh_ms {
            return true;
        }
        let bps = rate(u128::from(cur.bytes - p.bytes), dt);
        let claim = att
            .extra
            .get(CLAIM)
            .and_then(Value::as_u64)
            .unwrap_or(self.cold_bps);
        att.extra.insert(CLAIM.into(), json!(claim.max(bps)));
        let row = json!({"at_ms":now, "bps":bps});
        if !att
            .extra
            .get(SAMPLE)
            .is_some_and(|r| fresh(r, now, self.history_ms).is_some_and(|b| b > bps))
        {
            att.extra.insert(SAMPLE.into(), row.clone());
        }
        self.learn(&mut snap.extra, key(&JobEngine::kind_key(job)), row, now);
        true
    }

    fn measured(self, snap: &StoreSnapshot, kind: &KindKey, now: u64) -> Option<u64> {
        snap.extra
            .get(BOOK)
            .and_then(|b| b.get(key(kind)))
            .and_then(|row| fresh(row, now, self.history_ms))
    }

    pub(crate) fn demand(self, snap: &StoreSnapshot, kind: &KindKey, now: u64) -> u64 {
        self.measured(snap, kind, now).unwrap_or(self.cold_bps)
    }

    /// The I/O stall bar of its own a kind has: its runs were measured and hardly write.
    pub(crate) fn light_io_bar(self, snap: &StoreSnapshot, kind: &KindKey, now: u64) -> Option<f64> {
        self.measured(snap, kind, now).filter(|bps| *bps < self.writer_bps).map(|_| self.light_io_pct)
    }

    // The new scope owned zero bytes at the pre-dispatch probe. Use that earlier node
    // uptime as a conservative lower bound on the first interval's rate: a build can
    // do all its writes before the first watchdog read. observe rejects stale gaps.
    pub(crate) fn launch_sample(node: &NodeRecord) -> Option<AttemptSample> {
        let dev = node.extra.get(DEVICE)?;
        Some(AttemptSample {
            boot: dev["boot"].as_str()?.to_owned(),
            device: dev["device"].as_str()?.to_owned(),
            time_ms: dev["time_ms"].as_u64()?,
            bytes: 0,
        })
    }

    /// Return remaining bandwidth for ranking heavy writers; cold/light work retains ordinary CPU ranking.
    pub(crate) fn fit(
        self,
        snap: &StoreSnapshot,
        node: &NodeRecord,
        requested: Option<u64>,
        exclude: &str,
        now: u64,
        in_flight: &std::sync::Mutex<std::collections::BTreeSet<String>>,
    ) -> Result<u64, String> {
        if self.budget_pct == 0 {
            return Ok(0);
        }
        let need = requested.unwrap_or(self.cold_bps);
        if need == 0 {
            return Ok(0);
        }
        let measured = node
            .extra
            .get(SPEED)
            .and_then(|r| fresh(r, now, self.fresh_ms));
        let speed = measured.unwrap_or(self.unknown_bps);
        let budget = (u128::from(speed) * u128::from(self.budget_pct) / 100) as u64;
        // A p0 bump detaches the old attempt before asking its executor to stop.
        // The replacement can have the very same job id, so count by attempt here.
        // Launch and exit update this set under the store lock (engine::InFlight).
        let detached = in_flight
            .lock()
            .map_err(|_| "write_budget: cannot read attempts in flight".to_owned())?
            .iter()
            .filter_map(|id| snap.attempts.get(id))
            .filter(|a| a.host == node.host)
            .filter(|a| {
                !snap.jobs.get(&a.job_id).is_some_and(|j| {
                    j.job_id != exclude
                        && j.state.is_live()
                        && j.assigned_host.as_ref() == Some(&node.host)
                        && j.current_attempt_id.as_ref() == Some(&a.attempt_id)
                })
            })
            .map(|a| {
                a.extra
                    .get(CLAIM)
                    .and_then(Value::as_u64)
                    .unwrap_or(self.cold_bps)
            })
            .fold(0u64, u64::saturating_add);
        let used = snap
            .jobs
            .values()
            .filter(|j| {
                j.job_id != exclude
                    && j.state.is_live()
                    && j.assigned_host.as_ref() == Some(&node.host)
            })
            .map(|j| {
                j.current_attempt_id
                    .as_ref()
                    .and_then(|id| snap.attempts.get(id))
                    .and_then(|a| a.extra.get(CLAIM))
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| self.demand(snap, &JobEngine::kind_key(j), now))
            })
            .fold(detached, u64::saturating_add);
        let left = budget.saturating_sub(used);
        if need > left {
            let source = if measured.is_some() {
                "measured"
            } else {
                "unknown or stale; fallback"
            };
            return Err(format!("write_budget: {} reserved {used} + need {need} exceeds {budget} B/s ({source} {speed} B/s, {}%)", node.host, self.budget_pct));
        }
        Ok(if need >= self.writer_bps { left } else { 0 })
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_hot_io_ignores_idle_resets_and_stale_rates() {
        let snap = StoreSnapshot::new("test", 1, "test".into());
        let mut p = Policy::read(&FabConfig::for_dir("."), &snap);
        let flights = Default::default();
        p.budget_pct = 75;
        p.unknown_bps = 1_000_000;
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host":"slow", "total_cores":32, "status":"online", "labels":{}, "last_seen_ms":0,
            "disk_total_bytes":0, "disk_used_bytes":0, "gc_runs":0
        }))
        .unwrap();
        let mut sample = DeviceSample {
            boot: "a".into(),
            device: "8:0".into(),
            trim: Some(false),
            ..Default::default()
        };
        p.device(&mut node, Some(&sample), 0);
        assert_eq!(node.extra["disk_trim"], false);
        assert!(!node.extra.contains_key(SPEED));
        sample.time_ms = 10_000;
        sample.sectors = 300_000;
        sample.busy_ms = 10_000;
        p.device(&mut node, Some(&sample), 10_000);
        assert!(
            !node.extra.contains_key(SPEED),
            "a short cached burst is no sustained rate"
        );
        sample.time_ms = 32_000;
        sample.sectors = 375_000;
        sample.busy_ms = 30_000;
        sample.write_ms = 40_000;
        p.device(&mut node, Some(&sample), 32_000);
        assert_eq!(node.extra[SPEED]["bps"], 6_000_000);
        assert!(p
            .fit(&snap, &node, Some(4_500_000), "", 32_000, &flights)
            .is_ok());
        assert!(p
            .fit(&snap, &node, Some(4_500_001), "", 32_000, &flights)
            .is_err());
        sample.time_ms += 32_000;
        sample.sectors += 1;
        sample.busy_ms += 32_000;
        sample.write_ms += 1; // device saturated with reads
        p.device(&mut node, Some(&sample), 64_000);
        assert_eq!(node.extra[SPEED]["at_ms"], 32_000);
        assert!(p
            .fit(&snap, &node, None, "", 32_001 + p.fresh_ms, &flights)
            .unwrap_err()
            .contains("fallback"));
        sample.boot = "b".into();
        p.device(&mut node, Some(&sample), 65_000);
        assert!(!node.extra.contains_key(SPEED));
        p.device(&mut node, None, 66_000);
        assert!(!node.extra.contains_key("disk_trim"));
        p.budget_pct = 0;
        assert_eq!(
            p.fit(&snap, &node, Some(u64::MAX), "", 66_000, &flights),
            Ok(0)
        );
    }

    #[test]
    fn a_bumped_attempt_holds_its_writes_until_executor_exit() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        let mut p = Policy::read(&FabConfig::for_dir("."), &snap);
        p.budget_pct = 100;
        p.unknown_bps = 6_000_000;
        let node: NodeRecord = serde_json::from_value(json!({
            "host":"slow", "total_cores":32, "status":"online", "labels":{}, "last_seen_ms":0,
            "disk_total_bytes":0, "disk_used_bytes":0, "gc_runs":0
        }))
        .unwrap();
        snap.jobs.insert("j".into(), serde_json::from_value(json!({
            "job_id":"j", "project":"a", "repo":"r", "submitted_by":"user", "command":["cargo","build"],
            "state":"RUNNING", "env":{}, "min_cores":1, "max_cores":4, "allocated_cores":4,
            "strict":false, "exclude_hosts":[], "land_priority":false, "attempt_count":1,
            "assigned_host":"slow", "current_attempt_id":"a", "artifacts":[], "created_ms":1, "updated_ms":5
        })).unwrap());
        snap.attempts.insert(
            "a".into(),
            serde_json::from_value(json!({
                "attempt_id":"a", "job_id":"j", "attempt_num":1, "host":"slow", "cores":4,
                "state":"RUNNING", "started_ms":2, "write_reserved_bps":4_000_000
            }))
            .unwrap(),
        );
        let flights = std::sync::Mutex::new(std::collections::BTreeSet::from(["a".to_owned()]));
        assert!(p
            .fit(&snap, &node, Some(2_000_000), "", 5, &flights)
            .is_ok());
        let j = snap.jobs.get_mut("j").unwrap();
        j.state = crate::store::JobState::Accepted;
        j.current_attempt_id = None;
        j.assigned_host = None;
        snap.attempts.get_mut("a").unwrap().state = crate::store::JobState::Cancelled;
        assert!(p
            .fit(&snap, &node, Some(4_000_000), "gate", 6, &flights)
            .is_err());
        assert!(p
            .fit(&snap, &node, Some(4_000_000), "j", 6, &flights)
            .is_err());
        flights.lock().unwrap().clear();
        assert!(p
            .fit(&snap, &node, Some(4_000_000), "gate", 7, &flights)
            .is_ok());
    }

    #[test]
    fn write_history_recovers_from_durable_attempts_without_snapshot_extras() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        let p = Policy::read(&FabConfig::for_dir("."), &snap);
        snap.jobs.insert("j".into(), serde_json::from_value(json!({
            "job_id":"j", "project":"a", "repo":"r", "submitted_by":"user", "command":["cargo","build"],
            "state":"SUCCEEDED", "env":{}, "min_cores":1, "max_cores":4, "allocated_cores":4,
            "strict":false, "exclude_hosts":[], "land_priority":false, "attempt_count":1,
            "artifacts":[], "created_ms":1, "updated_ms":5
        })).unwrap());
        snap.attempts.insert(
            "a".into(),
            serde_json::from_value(json!({
                "attempt_id":"a", "job_id":"j", "attempt_num":1, "host":"disk", "cores":4,
                "state":"SUCCEEDED", "started_ms":2, "write_sample":{"at_ms":4,"bps":4_000_000}
            }))
            .unwrap(),
        );
        let k = JobEngine::kind_key(&snap.jobs["j"]);
        assert_eq!(p.demand(&snap, &k, 5), p.cold_bps);
        p.restore(&mut snap, 5);
        assert_eq!(p.demand(&snap, &k, 5), 4_000_000);
        p.restore(&mut snap, p.history_ms + 5);
        assert!(!snap.extra.contains_key(BOOK));
    }

    #[test]
    fn write_history_is_bounded_scoped_and_expires_without_refresh_from_light_windows() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        let mut p = Policy::read(&FabConfig::for_dir("."), &snap);
        p.max_kinds = 1;
        let mut k = KindKey {
            project: "a".into(),
            repo: "r".into(),
            kind: "build".into(),
            family: None,
            tests: None,
        };
        p.learn(
            &mut snap.extra,
            key(&k),
            json!({"at_ms":1,"bps":7_000_000}),
            1,
        );
        p.learn(&mut snap.extra, key(&k), json!({"at_ms":2,"bps":0}), 2);
        assert_eq!(p.demand(&snap, &k, 2), 7_000_000);
        assert_eq!(p.demand(&snap, &k, p.history_ms + 2), p.cold_bps);
        k.project = "b".into();
        assert_eq!(p.demand(&snap, &k, 2), p.cold_bps);
        p.learn(&mut snap.extra, key(&k), json!({"at_ms":3,"bps":0}), 3);
        assert_eq!(p.demand(&snap, &k, 3), 0);
        assert_eq!(snap.extra[BOOK].as_object().unwrap().len(), 1);
        assert!(validate("placement.write_budget_pct", &json!(101)).is_err());
        assert!(validate("placement.write_window_ms", &json!(0)).is_err());
    }
}
