//! Shared reader for the Gen5 stalled-lane projection. The writer runs off the request path
//! and publishes by atomic replacement. A failed read is not an empty inventory.

use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

pub const FILE_NAME: &str = "stalled-lanes.json";
pub const SCHEMA_VERSION: u32 = 1;
// Format bound, not a sampling limit. Oversize snapshots are unread, never silently truncated.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct Snapshot {
    pub schema_version: u32,
    pub main: String,
    pub ref_digest: String,
    pub measured_at_epoch: u64,
    pub complete: bool,
    pub leaves: Vec<Leaf>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Leaf {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub tip: String,
    pub seat: Option<String>,
    pub committer_epoch: u64,
    pub status: Status,
    pub queued: bool,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
    pub crates: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Novel,
    Conflict,
    LandedInContent,
    Unread,
}

impl Leaf {
    /// A review lead, not proof of duplication or authorization to operate on a ref.
    pub fn is_candidate(&self) -> bool {
        !self.queued && matches!(self.status, Status::Novel | Status::Conflict)
    }
}

/// Read one complete, fresh inventory from the front's state root. Use the observed
/// clock, not the file's mtime. The caller still owns routing, roster and age policy.
pub fn read(state_root: &Path, now: u64, max_age_s: u64) -> Result<Snapshot, String> {
    let (bytes, _) = crate::fs::read_no_follow(&state_root.join(FILE_NAME), MAX_BYTES, false)
        .map_err(|err| format!("stalled lane inventory unread: {err}"))?;
    parse(&bytes, now, max_age_s)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn clean_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// A ref name git itself accepts (git check-ref-format): non-empty `/`-separated parts, none starting with `.` or ending
/// `.lock`, no `..`, no `@{`, and none of space, control bytes, `~ ^ : ? * [ \\`. A branch named `lane/a+b` or
/// `user@x` is a ref like any other, so one such leaf never voids the whole inventory (neon e0f2effb P1).
fn ref_ok(name: &str) -> bool {
    name != "@"
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with(".lock")
                && part.bytes().all(|b| b > b' ' && b != 0x7f && !b"~^:?*[\\".contains(&b))
        })
}

fn parse(bytes: &[u8], now: u64, max_age_s: u64) -> Result<Snapshot, String> {
    let snapshot: Snapshot = serde_json::from_slice(bytes)
        .map_err(|err| format!("stalled lane inventory malformed: {err}"))?;
    if snapshot.schema_version != SCHEMA_VERSION {
        return Err("stalled lane inventory has an unsupported schema".into());
    }
    if !snapshot.complete {
        return Err("stalled lane inventory is incomplete".into());
    }
    if !lower_hex(&snapshot.main, 40) || !lower_hex(&snapshot.ref_digest, 64) {
        return Err("stalled lane inventory lacks a pinned main or ref set".into());
    }
    let age = now
        .checked_sub(snapshot.measured_at_epoch)
        .ok_or("stalled lane inventory is from the future")?;
    if age > max_age_s {
        return Err("stalled lane inventory is stale".into());
    }
    let mut refs = HashSet::new();
    let mut tips = HashSet::new();
    for leaf in &snapshot.leaves {
        if !lower_hex(&leaf.tip, 40)
            || leaf.tip == snapshot.main
            || !ref_ok(&leaf.ref_name)
            || !refs.insert(&leaf.ref_name)
            || !tips.insert(&leaf.tip)
            || leaf.seat.as_deref().is_some_and(|seat| !clean_label(seat))
            || !leaf.crates.iter().all(|name| clean_label(name))
            || leaf.status == Status::Unread
        {
            return Err("stalled lane inventory has invalid, duplicate, or unread leaves".into());
        }
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        json!({
            "schema_version": 1, "main": "a".repeat(40), "ref_digest": "c".repeat(64),
            "measured_at_epoch": 400, "complete": true,
            "leaves": [{"ref":"origin/lane/stalled", "tip": "b".repeat(40), "seat": null,
                "committer_epoch": 200, "status": "novel", "queued": false, "added": 12,
                "deleted": 3, "crates": ["fleetd-tasks"]}]
        })
    }

    fn read_fixture(value: &Value, now: u64) -> Result<Snapshot, String> {
        parse(&serde_json::to_vec(value).unwrap(), now, 20)
    }

    #[test]
    fn fresh_pinned_complete_can_report_a_candidate_or_an_empty_inventory() {
        let mut value = fixture();
        let got = read_fixture(&value, 420).unwrap();
        assert_eq!(got.leaves[0].crates, ["fleetd-tasks"]);
        assert!(got.leaves[0].is_candidate());
        value["leaves"][0]["queued"] = json!(true);
        assert!(!read_fixture(&value, 420).unwrap().leaves[0].is_candidate());
        value["leaves"] = json!([]);
        assert!(read_fixture(&value, 420).unwrap().leaves.is_empty());
    }

    #[test]
    fn stale_partial_or_unbound_cannot_be_mistaken_for_an_empty_inventory() {
        let value = fixture();
        assert!(read_fixture(&value, 399).unwrap_err().contains("future"));
        assert!(read_fixture(&value, 421).unwrap_err().contains("stale"));
        for (key, bad) in [
            ("schema_version", json!(2)),
            ("main", json!("HEAD")),
            ("complete", json!(false)),
        ] {
            let mut v = value.clone();
            v[key] = bad;
            assert!(read_fixture(&v, 420).is_err());
        }
    }

    #[test]
    fn a_ref_git_accepts_reads_and_one_git_refuses_is_refused() {
        for good in ["origin/lane/a+b", "origin/lane/user@x", "origin/lane/v1.2"] {
            let mut value = fixture();
            value["leaves"][0]["ref"] = json!(good);
            assert!(read_fixture(&value, 420).is_ok(), "{good} is a ref git accepts");
        }
        for bad in ["origin/lane/a..b", "origin/lane/x@{1}", "origin/lane/.hidden", "origin/lane/a b", "origin//lane"] {
            let mut value = fixture();
            value["leaves"][0]["ref"] = json!(bad);
            assert!(read_fixture(&value, 420).is_err(), "{bad} is no ref");
        }
    }

    #[test]
    fn false_completeness_and_duplicate_rows_do_not_authorize_consumers() {
        let mut value = fixture();
        let first = value["leaves"][0].clone();
        value["leaves"] = json!([first.clone(), first]);
        assert!(read_fixture(&value, 420).unwrap_err().contains("duplicate"));
        value["leaves"] = json!([value["leaves"][0].clone()]);
        value["leaves"][0]["status"] = json!("unread");
        assert!(read_fixture(&value, 420).unwrap_err().contains("unread"));
    }
}
