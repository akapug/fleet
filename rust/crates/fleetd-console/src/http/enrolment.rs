//! Whether the owner still stands behind the device that approved a window: his lists as they read now, and every change of
//! them since the approval. The one settings writer appends each change to `settings-changes.jsonl` before it takes effect
//! (fleetd-store `products_write`), so a device taken off and put back while nobody used its window is seen at the next look.
use super::device::enrolled;
use fleetd_infra::device_map;
use fleetd_infra::settings_until::until_view;
use fleetd_infra::time::{parse_ts_epoch, UtcTimestamp};
use fleetd_store::settings::products::{is_racy, stat_sig, StatSig, CHANGES};
use serde_json::{Map, Value};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::{Arc, Mutex};

const LISTS: [&str; 3] = ["console.owner_devices", "console.owner_logins", device_map::KEY];

struct Change {
    at: u64,
    key: String,
    before: Value,
    after: Value,
}

/// The changes last read, and of which file.
#[derive(Default)]
pub(super) struct Ledger(Mutex<Option<(StatSig, Arc<Vec<Change>>)>>);

pub(super) struct Enrolment {
    now: Map<String, Value>,
    /// Oldest first.
    changes: Arc<Vec<Change>>,
}

impl Ledger {
    /// An error: the settings or their history did not read, so nobody can say what the owner took back.
    pub(super) fn read(&self, global: &Path, max_bytes: usize) -> Result<Enrolment, String> {
        let (doc, _) = crate::owner_reads::read_json_opt(&global.join("settings.json"), max_bytes)?.ok_or("no settings file")?;
        let clock = UtcTimestamp::now().ok_or("no clock")?;
        let mut now = until_view(doc.as_object().ok_or("the settings are no object")?, clock.as_unix_f64());
        now.retain(|key, _| LISTS.contains(&key.as_str()));
        fleetd_infra::settings_keyed::merge_shipped(&mut now, fleetd_infra::settings_read::shipped_fleet_json());
        fleetd_infra::device_map::state_shipped(&mut now);
        Ok(Enrolment { now, changes: self.changes(&global.join(CHANGES)).map_err(|e| format!("the settings history: {e}"))? })
    }

    fn changes(&self, path: &Path) -> io::Result<Arc<Vec<Change>>> {
        let sig = match stat_sig(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Arc::default()),
            sig => sig?,
        };
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, changes)) = held.as_ref().filter(|(of, _)| *of == sig) {
            return Ok(Arc::clone(changes));
        }
        let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
        }
        let mut changes = Vec::new();
        for line in fleetd_infra::lines::Lines::new(file, 0).text() {
            if let Some(c) = change(&line?)? {
                changes.push(c);
            }
        }
        let changes = Arc::new(changes);
        *held = (!is_racy(&sig)).then(|| (sig, Arc::clone(&changes)));
        Ok(changes)
    }
}

/// The change of one of the lists for the whole host that a line of the history says; a refused write is none, and an
/// unreadable line is an error.
fn change(line: &str) -> io::Result<Option<Change>> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    let mut row: Value = serde_json::from_str(line).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    if !row.is_object() {
        return Err(io::Error::new(ErrorKind::InvalidData, "history row is not a JSON object"));
    }
    let Some(key) = row.get("key").and_then(Value::as_str).filter(|key| LISTS.contains(key)).map(str::to_owned) else {
        return Ok(None);
    };
    if row["phase"] == "refused" || row["op"] == "readback" || !row["project"].is_null() {
        return Ok(None);
    }
    let at = row["ts"]
        .as_str()
        .and_then(parse_ts_epoch)
        .filter(|epoch| epoch.is_finite() && *epoch >= 0.0)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid history row timestamp"))? as u64;
    let Some([before, after]) = row["change"].as_array_mut().map(Vec::as_mut_slice) else {
        return Err(io::Error::new(ErrorKind::InvalidData, "invalid history row change"));
    };
    Ok(Some(Change { at, key, before: before.take(), after: after.take() }))
}

impl Enrolment {
    /// Whether the owner took `binding` off his list, or named it a worker, now or at any time since the approval at `since`.
    /// Only lists that read say so. An approval an older release kept without its time answers for now alone.
    pub(super) fn gone(&self, binding: &str, since: Option<u64>) -> bool {
        let off = |lists: &Map<String, Value>| enrolled(lists, binding) == Some(false);
        if off(&self.now) {
            return true;
        }
        let Some(since) = since else { return false };
        // Back from the lists of now, one change at a time: each stood from its change to the next.
        let mut lists = self.now.clone();
        for change in self.changes.iter().rev().filter(|change| change.at >= since) {
            put(&mut lists, change, &change.after);
            if off(&lists) {
                return true;
            }
            put(&mut lists, change, &change.before);
            // In the approval's own second, what stood before may be older than the approval.
            if change.at > since && off(&lists) {
                return true;
            }
        }
        false
    }
}

fn put(lists: &mut Map<String, Value>, change: &Change, value: &Value) {
    if value.is_null() { lists.remove(&change.key); } else { lists.insert(change.key.clone(), value.clone()); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PHONE: &str = "sam@example.invalid/phone";

    fn enrolment(now: Value, changes: &[Value]) -> Enrolment {
        Enrolment {
            now: now.as_object().unwrap().clone(),
            changes: Arc::new(changes.iter().filter_map(|row| change(&row.to_string()).unwrap()).collect()),
        }
    }

    fn row(second: u32, key: &str, before: Value, after: Value) -> Value {
        json!({"ts": format!("1970-01-01T00:01:{second:02}Z"), "product": "fleet", "op": "set", "key": key, "change": [before, after], "who": "sam", "why": "x", "project": null})
    }

    #[test]
    fn a_device_that_was_off_the_list_since_the_approval_is_gone() {
        let on = json!({"console.owner_devices": [PHONE], "console.worker_devices": ["build/worker"]});
        let (with, without) = (json!([PHONE]), json!(["sam@example.invalid/laptop"]));
        let taken = || row(10, "console.owner_devices", with.clone(), without.clone());
        let back = || row(20, "console.owner_devices", without.clone(), with.clone());
        let gone = |rows: &[Value], since| enrolment(on.clone(), rows).gone(PHONE, since);
        assert!(!gone(&[], Some(60)));
        assert!(gone(&[taken(), back()], Some(65)), "taken off and put back with no use between");
        assert!(gone(&[taken(), back()], Some(70)), "taken off in the approval's own second");
        assert!(!gone(&[taken(), back()], Some(80)), "approved in the second it was put back");
        assert!(!gone(&[taken(), back()], Some(85)), "approved after it was put back");
        assert!(gone(&[back()], Some(65)), "it was off before it was put back, however that came: a timed word that ran out");
        assert!(!gone(&[taken(), back()], None), "no time of approval: only now counts");
        assert!(enrolment(on.clone(), &[]).gone("sam@example.invalid/tablet", None), "a device on no list is gone now");
        // A worker's name on it, and a login taken back, count the same.
        assert!(gone(&[row(10, "console.worker_devices", json!(["build/worker"]), json!(["build/worker", "spare/phone"])),
            row(20, "console.worker_devices", json!(["build/worker", "spare/phone"]), json!(["build/worker"]))], Some(65)));
        let by_login = json!({"console.owner_logins": ["sam@example.invalid"], "console.worker_devices": []});
        assert!(enrolment(by_login.clone(), &[row(10, "console.owner_logins", json!(["sam@example.invalid"]), json!([])),
            row(20, "console.owner_logins", json!([]), json!(["sam@example.invalid"]))]).gone(PHONE, Some(65)));
        // His login named first and the device taken off the list after it: he stood behind it all along.
        assert!(!enrolment(by_login, &[row(10, "console.owner_logins", json!([]), json!(["sam@example.invalid"])),
            row(20, "console.owner_devices", with.clone(), json!([]))]).gone(PHONE, Some(65)));
        // What is no change of the host's lists, and a list that does not read, take nothing away.
        let (mut refused, mut project) = (taken(), taken());
        refused["phase"] = json!("refused");
        project["project"] = json!("garden");
        assert!(!gone(&[refused, project, back()][..2], Some(65)));
        assert!(!gone(&[row(10, "console.owner_devices", with.clone(), json!(["no pair"])), row(20, "console.owner_devices", json!("x"), with.clone())], Some(65)));
        for unread in [json!({"console.owner_devices": "x"}), json!({"console.owner_devices": [PHONE], "console.worker_devices": ["no pair"]}), json!({"console.owner_devices": [PHONE]}), json!({"console.owner_logins": [7]})] {
            assert!(!enrolment(unread.clone(), &[]).gone(PHONE, Some(65)), "{unread}");
        }
    }

    #[test]
    fn corrupt_or_malformed_history_lines_fail_closed() {
        assert!(change("").unwrap().is_none());
        assert!(change("   ").unwrap().is_none());
        assert!(change(r#"{"ts":"2026-12-23T20:00:00Z","op":"set","key":"console.window_ttl_s","change":[43200,0],"project":null}"#).unwrap().is_none());
        let mut bad_ts = row(10, "console.owner_devices", json!([]), json!([]));
        bad_ts["ts"] = json!("not-a-timestamp");
        let mut neg_ts = row(10, "console.owner_devices", json!([]), json!([]));
        neg_ts["ts"] = json!("1969-12-31T23:59:59Z");
        let mut missing_ts = row(10, "console.owner_devices", json!([]), json!([]));
        missing_ts.as_object_mut().unwrap().remove("ts");
        let mut one_change = row(10, "console.owner_devices", json!([]), json!([]));
        one_change["change"] = json!([[]]);
        let mut three_change = row(10, "console.owner_devices", json!([]), json!([]));
        three_change["change"] = json!([[], [], []]);
        let mut non_array_change = row(10, "console.owner_devices", json!([]), json!([]));
        non_array_change["change"] = json!("nope");
        for line in [
            r#"{"ts":"2026-12-23T20:00:00Z","key":"console.owner_devices","change":["#.to_owned(),
            r#"{"ts":"2026-12-23T20:00:00Z","key":"cons"#.to_owned(),
            "[]".to_owned(),
            "\"scalar\"".to_owned(),
            bad_ts.to_string(),
            neg_ts.to_string(),
            missing_ts.to_string(),
            one_change.to_string(),
            three_change.to_string(),
            non_array_change.to_string(),
        ] {
            let err = change(&line).err().unwrap_or_else(|| panic!("expected Err for {line}"));
            assert_eq!(err.kind(), ErrorKind::InvalidData, "{line}");
        }
    }
}
