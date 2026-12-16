//! The SessionStart custody seam for gen3's `resumeturn` store. The transcript is examined before
//! the hook answers; only a delivered answer may spend that observation, under the producer's lock.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{LockGuard, ReplaceOptions, open_no_follow, read_regular, replace_atomic};
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::events::receipts;
use serde_json::{Map, Value, json};

const GROWTH_CAP: u64 = 4 * 1024 * 1024;
const NOT_VOUCHED: &str = "compaction the PreCompact record doesn't vouch for — answered here, no resume typed (the loud path is cut)";
const NOT_CONSUMED: &str =
    "native autocompaction unconsumed — the record changed between the read and the consume";

fn state_path(global: &Path) -> PathBuf {
    global.join(".state/resumeturn.json")
}

fn read_store(path: &Path) -> Option<Map<String, Value>> {
    match read_regular(path) {
        Ok(bytes) => match fleetd_infra::json::decode_strict(&bytes).ok()? {
            Value::Object(store) => Some(store),
            _ => None,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Map::new()),
        Err(_) => None,
    }
}

pub(super) struct Snapshot {
    key: String,
    store: Option<Map<String, Value>>,
}

impl Snapshot {
    pub(super) fn read(global: &Path, seat: Option<&str>, session: &str) -> Self {
        let key = seat.filter(|s| !s.is_empty()).map_or_else(
            || format!("session:{}", session.chars().take(8).collect::<String>()),
            str::to_string,
        );
        Self {
            key,
            store: read_store(&state_path(global)),
        }
    }

    /// Epoch provenance is deliberately weaker than an auto-compaction proof, even on non-compacts.
    pub(super) fn epoch_vouch(&self, session: &str) -> &'static str {
        match &self.store {
            None => "unknown",
            Some(store) if record(store.get(&self.key), session).is_some() => "vouched",
            Some(_) => "unvouched",
        }
    }

    pub(super) fn plan(
        &self,
        session: &str,
        transcript: Option<&str>,
        spiral: Option<&str>,
        window: Option<&str>,
        actor: &str,
    ) -> Value {
        let spiral = seconds(spiral, 900.0);
        let proof = (|| {
            let path = Path::new(transcript?);
            let entry = self.store.as_ref()?.get(&self.key)?;
            let now = now()?;
            let (rec, at) = native_auto(entry, session, now, spiral)?;
            transcript_binds(path, rec, at).then(|| digest(&self.key, rec))
        })();
        // No transcript path or bytes are handed to the rule or journalled for settlement.
        json!({"key": self.key, "proof": proof, "spiral": spiral.to_string(),
               "window": seconds(window, 3600.0).to_string(), "actor": actor})
    }
}

fn seconds(raw: Option<&str>, default: f64) -> f64 {
    raw.and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(default)
}

fn now() -> Option<f64> {
    UtcTimestamp::now().map(UtcTimestamp::as_unix_f64)
}

fn record<'a>(entry: Option<&'a Value>, session: &str) -> Option<&'a Map<String, Value>> {
    let rec = entry?.get("precompact")?.as_object()?;
    (rec.get("session")?.as_str()? == session
        && rec.get("agent") == Some(&Value::Null)
        && !rec.contains_key("consumed"))
    .then_some(rec)
}

fn native_auto<'a>(
    entry: &'a Value,
    session: &str,
    now: f64,
    spiral: f64,
) -> Option<(&'a Map<String, Value>, f64)> {
    let rec = record(Some(entry), session)?;
    let at = rec.get("at")?.as_f64()?;
    if rec.get("trigger")?.as_str()? != "auto" || !(0.0..spiral).contains(&(now - at)) {
        return None;
    }
    if let Some(last) = entry.get("last_at") {
        if at <= last.as_f64()? {
            return None;
        }
    }
    Some((rec, at))
}

fn digest(key: &str, rec: &Map<String, Value>) -> String {
    sha256_hex(json!([key, rec]).to_string().as_bytes())
}

fn transcript_binds(path: &Path, rec: &Map<String, Value>, at: f64) -> bool {
    let read = || -> Option<Vec<u8>> {
        let len = rec.get("transcript_len")?.as_u64()?;
        let ino = rec.get("transcript_ino")?.as_u64()?;
        let dev = rec.get("transcript_dev")?.as_u64()?;
        // One regular descriptor: stat and read cannot see different files, and a FIFO cannot stall the hook.
        // fail-open-allow: as in gen3, an unreadable transcript leaves the hook answer alone but cannot vouch for a write.
        let mut file = open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
        let meta = file.metadata().ok()?;
        let grown = meta.len().checked_sub(len)?;
        if !meta.is_file() || meta.ino() != ino || meta.dev() != dev || grown > GROWTH_CAP {
            return None;
        }
        file.seek(SeekFrom::Start(len)).ok()?;
        let mut region = vec![0; grown as usize];
        file.read_exact(&mut region).ok()?;
        Some(region)
    };
    read().is_some_and(|region| {
        region.split(|b| *b == b'\n').all(|line| {
            if line.iter().all(u8::is_ascii_whitespace) {
                return true;
            }
            let Ok(Value::Object(row)) = serde_json::from_slice(line) else {
                return false;
            };
            if row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                return false;
            }
            !matches!(
                row.get("type").and_then(Value::as_str),
                Some("user" | "assistant")
            ) || row
                .get("timestamp")
                .and_then(Value::as_str)
                // Only a harness timestamp proves a late flush. In particular, the legacy
                // ISO reader admits 24:00, which gen3's datetime.fromisoformat rejects.
                .filter(|stamp| !stamp.ends_with('z'))
                .and_then(UtcTimestamp::parse_rfc3339)
                .is_some_and(|t| t.as_unix_f64() < at)
        })
    })
}

/// The unnamed native result records no new charge; it only ages the old stamps.
fn charge_unnamed(entry: &mut Map<String, Value>, now: f64, window: f64) -> Option<()> {
    let mut stamps = match entry.remove("at") {
        None => Vec::new(),
        Some(Value::Array(stamps)) => stamps,
        _ => return None,
    };
    stamps.retain(|t| number(t).is_some_and(|t| now - t < window));
    if let Some(undelivered) = entry.get_mut("undelivered") {
        let mut old = match undelivered.take() {
            Value::Null => Vec::new(),
            Value::Array(old) => old,
            _ => return None,
        };
        old.retain(|t| number(t).is_some_and(|n| stamps.iter().any(|s| number(s) == Some(n))));
        *undelivered = Value::Array(old);
    }
    let mut receipts = match entry.remove("receipts") {
        Some(Value::Object(receipts)) => receipts,
        _ => Map::new(),
    };
    receipts.retain(|_, v| number(v).is_some());
    entry.remove("attempts");
    entry.insert("at".into(), Value::Array(stamps));
    entry.insert("receipts".into(), Value::Object(receipts));
    Some(())
}

fn number(value: &Value) -> Option<f64> {
    // Unlike the evidence stamps, gen3's charge filter accepts booleans as old numeric rows.
    value
        .as_f64()
        .or_else(|| value.as_bool().map(|b| f64::from(u8::from(b))))
}

fn consume(global: &Path, session: &str, plan: &Value, proof: &str, now: f64) -> Option<String> {
    let key = plan.get("key")?.as_str()?;
    let spiral = plan
        .get("spiral")?
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let window = plan
        .get("window")?
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let path = state_path(global);
    let _lock = LockGuard::try_exclusive(&path.with_extension("json.lock")).ok()?;
    let mut store = read_store(&path)?;
    let entry = store.get_mut(key)?;
    let (rec, at) = native_auto(entry, session, now, spiral)?;
    if digest(key, rec) != proof {
        return None;
    }
    let why = format!(
        "PreCompact said trigger=auto {:.0}s ago and the transcript stands where it left it — the harness continues the interrupted turn itself",
        now - at
    );
    let entry = entry.as_object_mut()?;
    entry
        .get_mut("precompact")?
        .as_object_mut()?
        .insert("consumed".into(), json!(now));
    charge_unnamed(entry, now, window)?;
    entry.extend([
        ("mode".into(), json!("native-auto")),
        ("session".into(), json!(session)),
        ("detail".into(), json!(why)),
        ("last_at".into(), json!(now)),
    ]);
    let mut bytes = serde_json::to_vec_pretty(&store).ok()?;
    bytes.push(b'\n');
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).ok()?;
    Some(why)
}

pub(super) fn settle(
    global: &Path,
    fab_global: Option<&Path>,
    session: &str,
    plan: Option<&Value>,
) {
    let Some(plan) = plan.filter(|p| p.is_object()) else {
        return;
    };
    let (Some(now), Some(key), Some(actor)) = (
        now(),
        plan.get("key").and_then(Value::as_str),
        plan.get("actor").and_then(Value::as_str),
    ) else {
        return;
    };
    let summary = match plan.get("proof") {
        Some(Value::Null) => NOT_VOUCHED.into(),
        Some(Value::String(proof)) => consume(global, session, plan, proof, now).map_or_else(
            || NOT_CONSUMED.into(),
            |why| format!("native autocompaction — no resume injected, no alert ({why})"),
        ),
        _ => return,
    };
    // Like gen3 `pk.event`, the journal is Fab-owned and best effort. An unbound
    // journal loses only its receipt; it cannot redirect or block the native write.
    if let Some(fab_global) = fab_global.filter(|root| fs::create_dir_all(root).is_ok()) {
        receipts::record(fab_global, actor, "seat.resume-turn", key, &summary, now);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn seconds_rejects_non_finite_and_negative_values() {
        for bad in ["inf", "-inf", "infinity", "NaN", "-1", "-0.5", ""] {
            assert_eq!(seconds(Some(bad), 900.0), 900.0, "must reject {bad:?}");
        }
        assert_eq!(seconds(Some("120"), 900.0), 120.0);
        assert_eq!(seconds(Some("0"), 900.0), 0.0);
    }

    #[test]
    fn consume_rejects_non_finite_plan_windows() {
        let dir = std::env::temp_dir().join(format!("fleet-resume-hardening-{}", std::process::id()));
        for spiral in ["inf", "NaN", "-5"] {
            let plan = json!({"key": "seat-a", "spiral": spiral, "window": "3600"});
            assert!(consume(&dir, "s1", &plan, "deadbeef", 1_796_500_000.0).is_none());
        }
    }
}
