//! How fast each kind of job writes, and the I/O stall bar of one that hardly writes.
//!
//! A run's written bytes are read at each watchdog sweep against its node's own uptime, on one boot and device; the peak of
//! a kind's runs is kept for a day. A kind whose peak is under WRITER_BPS is judged by `placement.write_light_io_max_pct`
//! where that is above the shared bar; a kind with no measured peak keeps the shared one.
use crate::{
    compiler_use::KindKey,
    engine::JobEngine,
    store::{NodeRecord, StoreSnapshot},
    FabConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The hot disk of a node and when, by the node's uptime, its probe named it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSample {
    pub device: String,
    pub boot: String,
    pub time_ms: u64,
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
const DEVICE: &str = "hot_io";

/// The I/O stall bar (full avg60, percent) of a kind that hardly writes.
pub(crate) const LIGHT_IO: &str = "placement.write_light_io_max_pct";
/// A chosen start, not a measured limit: above a slow disk's ordinary stall, below one that has all its tasks waiting most of the time.
const DEFAULT_LIGHT_IO_MAX_PCT: f64 = 40.0;

/// The shortest time between two readings that gives a rate.
const WINDOW_MS: u64 = 30_000;
/// The longest: past it a rate says nothing of now.
const FRESH_MS: u64 = 900_000;
const HISTORY_MS: u64 = 86_400_000;
const MAX_KINDS: usize = 1024;
/// A kind whose peak is under this hardly writes.
const WRITER_BPS: u64 = 2_000_000;

pub(crate) fn validate(value: &Value) -> Result<(), String> {
    if value.as_f64().is_some_and(|v| (0.0..=100.0).contains(&v)) { Ok(()) } else { Err(format!("{LIGHT_IO} must be 0..=100 (0: one bar for every kind)")) }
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

pub(crate) fn device(node: &mut NodeRecord, sample: Option<&DeviceSample>) {
    match sample {
        Some(cur) => node.extra.insert(DEVICE.into(), json!(cur)),
        None => node.extra.remove(DEVICE),
    };
}

// One peak per kind, expiring from its own measurement (not extended by a quieter sample).
fn learn(
    extra: &mut std::collections::BTreeMap<String, Value>,
    k: String,
    row: Value,
    now: u64,
) {
    let Some(bps) = fresh(&row, now, HISTORY_MS) else {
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
        fresh(r, now, HISTORY_MS).is_some_and(|b| {
            b > bps || (b == bps && r["at_ms"].as_u64() >= row["at_ms"].as_u64())
        })
    }) {
        return;
    }
    book.insert(k, row);
    while book.len() > MAX_KINDS {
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
pub(crate) fn restore(snap: &mut StoreSnapshot, now: u64) {
    snap.extra.remove(BOOK);
    for a in snap.attempts.values() {
        let Some(row) = a
            .extra
            .get(SAMPLE)
            .filter(|r| fresh(r, now, HISTORY_MS).is_some())
        else {
            continue;
        };
        let Some(job) = snap.jobs.get(&a.job_id) else {
            continue;
        };
        learn(
            &mut snap.extra,
            key(&JobEngine::kind_key(job)),
            row.clone(),
            now,
        );
    }
}

pub(crate) fn observe(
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
        .is_some_and(|p| cur.time_ms - p.time_ms < WINDOW_MS)
    {
        return false;
    }
    att.extra.insert("write_io".into(), json!(cur));
    let Some(p) = prior else { return true };
    let dt = cur.time_ms - p.time_ms;
    if dt > FRESH_MS {
        return true;
    }
    let bps = rate(u128::from(cur.bytes - p.bytes), dt);
    let row = json!({"at_ms":now, "bps":bps});
    if !att
        .extra
        .get(SAMPLE)
        .is_some_and(|r| fresh(r, now, HISTORY_MS).is_some_and(|b| b > bps))
    {
        att.extra.insert(SAMPLE.into(), row.clone());
    }
    learn(&mut snap.extra, key(&JobEngine::kind_key(job)), row, now);
    true
}

fn measured(snap: &StoreSnapshot, kind: &KindKey, now: u64) -> Option<u64> {
    snap.extra
        .get(BOOK)
        .and_then(|b| b.get(key(kind)))
        .and_then(|row| fresh(row, now, HISTORY_MS))
}

/// The I/O stall bar of its own a kind has: its runs were measured and hardly write.
pub(crate) fn light_io_bar(config: &FabConfig, snap: &StoreSnapshot, kind: &KindKey, now: u64) -> Option<f64> {
    measured(snap, kind, now).filter(|bps| *bps < WRITER_BPS).map(|_| {
        snap.settings.get(LIGHT_IO).or_else(|| config.extra.get(LIGHT_IO)).filter(|v| validate(v).is_ok()).and_then(Value::as_f64).unwrap_or(DEFAULT_LIGHT_IO_MAX_PCT)
    })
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
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_history_recovers_from_durable_attempts_without_snapshot_extras() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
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
        assert_eq!(measured(&snap, &k, 5), None);
        restore(&mut snap, 5);
        assert_eq!(measured(&snap, &k, 5), Some(4_000_000));
        restore(&mut snap, HISTORY_MS + 5);
        assert!(!snap.extra.contains_key(BOOK));
    }

    #[test]
    fn write_history_is_scoped_and_expires_without_refresh_from_light_windows() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        let mut k = KindKey {
            project: "a".into(),
            repo: "r".into(),
            kind: "build".into(),
            family: None,
            tests: None,
        };
        learn(
            &mut snap.extra,
            key(&k),
            json!({"at_ms":1,"bps":7_000_000}),
            1,
        );
        learn(&mut snap.extra, key(&k), json!({"at_ms":2,"bps":0}), 2);
        assert_eq!(measured(&snap, &k, 2), Some(7_000_000));
        assert_eq!(measured(&snap, &k, HISTORY_MS + 2), None);
        k.project = "b".into();
        assert_eq!(measured(&snap, &k, 2), None);
        learn(&mut snap.extra, key(&k), json!({"at_ms":3,"bps":0}), 3);
        assert_eq!(measured(&snap, &k, 3), Some(0));
    }
}
