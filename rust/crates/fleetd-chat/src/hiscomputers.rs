//! Only a computer whose signed-in console his proven words came from is looked at: no other device of the household, and no
//! phone, which is on the network while he sleeps. No Tailscale here, or no such computer: nothing is written.

use crate::store::ChatStore;
use fleetd_infra::time::{epoch_ts, UtcTimestamp};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const RECORD_REL: &str = ".state/his-computers.jsonl";
/// What the daemon calls the systems of phones and tablets.
const PHONES: [&str; 2] = ["android", "ios"];

/// The names of the devices his proven words came from, as the network names them.
fn wrote_from(store: &ChatStore) -> Result<BTreeSet<String>, String> {
    let record = crate::ackop::owner_record_path(store, &store.settings());
    let prompts = crate::ackop_cache::owner_prompts(&record)?;
    Ok((0..prompts.len()).map(|n| &prompts.at(n).row).filter(|row| row.not_his.is_none()).filter_map(|row| row.device.as_deref()).map(str::to_ascii_lowercase).collect())
}

/// Each of `his` computers in the daemon's own `status`: whether it is there, and since when it is not.
fn there(status: &Value, his: &BTreeSet<String>) -> BTreeMap<String, (bool, Option<i64>)> {
    let Some(peers) = status["Peer"].as_object() else { return BTreeMap::new() };
    peers.values().filter_map(|peer| {
        let name = peer["DNSName"].as_str()?.split('.').next()?.to_ascii_lowercase();
        let phone = PHONES.iter().any(|os| peer["OS"].as_str().is_some_and(|has| has.eq_ignore_ascii_case(os)));
        if phone || !his.contains(&name) || peer["ShareeNode"] == true { return None; }
        let online = peer["Online"].as_bool()?;
        let seen = peer["LastSeen"].as_str().and_then(UtcTimestamp::parse_iso_utc).map(|at| at.as_unix_f64() as i64).filter(|at| *at > 0);
        Some((name, (online, seen.filter(|_| !online))))
    }).collect()
}

/// What the record says last of each computer: whether it is there, and the second of that change.
pub(crate) fn last(record: &Path) -> Result<BTreeMap<String, (bool, Option<i64>)>, String> {
    let bytes = match fleetd_infra::fs::read_regular(record) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", record.display())),
    };
    let lines = bytes.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    let at = |row: &Value| row["at"].as_str().and_then(UtcTimestamp::parse_iso_utc).map(|at| at.as_unix_f64() as i64);
    Ok(lines.filter_map(|row| Some((row["computer"].as_str()?.to_owned(), (row["there"].as_bool()?, at(&row))))).collect())
}

/// One look at the daemon's `status` at second `now`: a line for each of his computers that left or came back since the last.
/// It left when the daemon last saw it, which is before this look. -> how many lines were written.
pub fn look(store: &ChatStore, status: &Value, now: i64) -> Result<usize, String> {
    let found = there(status, &wrote_from(store)?);
    if found.is_empty() { return Ok(0); }
    let record: PathBuf = store.fleet_global().join(RECORD_REL);
    let before = last(&record)?;
    let rows: Vec<Value> = found.iter().filter(|(name, (online, _))| before.get(*name).map(|was| was.0) != Some(*online))
        .map(|(name, (online, left))| json!({"at": epoch_ts(left.unwrap_or(now)), "computer": name, "there": online, "looked": epoch_ts(now)})).collect();
    fleetd_infra::ownerwords::append_rows(&record, &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_he_wrote_from_is_written_down_when_it_goes_and_comes_and_nothing_else_is() {
        let dir = std::env::temp_dir().join(format!("his-computers-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"chat.owner_names": ["sam"]}).to_string()).unwrap();
        let wrote = |id: &str, device: &str, name: &str| json!({"id": id, "at": "2026-12-30T10:00:00Z", "session": null, "seat": null, "to": null, "speaker": "sam", "speaker_by": "console",
            "device": device, "device_name": name, "place": {"room": "general", "record": id}, "text": "hello"}).to_string();
        std::fs::write(dir.join(".state/owner-words.jsonl"), [wrote("a1", "device", "sams-laptop"), wrote("a2", "device", "sams-phone")].join("\n") + "\n").unwrap();
        let store = crate::store::resolve_chat_store(&dir, None);
        let status = |online: bool| json!({"Peer": {
            "k1": {"DNSName": "sams-laptop.example.test.", "OS": "linux", "Online": online, "LastSeen": "2027-01-01T13:30:00.1Z"},
            "k2": {"DNSName": "sams-phone.example.test.", "OS": "android", "Online": online, "LastSeen": "2027-01-01T13:30:00.1Z"},
            "k3": {"DNSName": "mias-laptop.example.test.", "OS": "macOS", "Online": online, "LastSeen": "2027-01-01T13:30:00.1Z"}}});
        let now = 1_798_810_800;
        assert_eq!((look(&store, &status(false), now), look(&store, &status(false), now + 30)), (Ok(1), Ok(0)));
        assert_eq!((look(&store, &status(true), now + 60), look(&store, &Value::Null, now + 90)), (Ok(1), Ok(0)));
        let rows: Vec<Value> = std::fs::read_to_string(dir.join(RECORD_REL)).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.iter().map(|r| (r["computer"].as_str().unwrap(), r["there"] == true, r["at"].as_str().unwrap().to_owned())).collect::<Vec<_>>(),
            [("sams-laptop", false, epoch_ts(1_798_810_200)), ("sams-laptop", true, epoch_ts(now + 60))]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
