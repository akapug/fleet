//! The disk step's plan: what one dry pass would move or delete, written down before anything goes. An apply acts only on the
//! entries of one plan whose bytes hash to the digest it was given, and only while an entry is still what the pass read:
//! the guard the trash reap's manifest gives its deletions (gc_trash.rs), for a step whose entries lie under many folders and
//! whose acts are two. A wrong digest, a row that does not parse or a missing totals row refuses the whole plan and every entry stays.
//!
//! A scheduled pass with `disk.auto_apply` on writes its plan, reads it back by the digest its writer computed and applies
//! that. An asked apply names a reviewed one: `fleet gc --step disk --apply --manifest PATH --manifest-sha256 HEX`. JSON lines: a
//! header, one row per entry, the totals. The newest `disk.plan_keep` are kept; what was done is in the moves ledger.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::gc_trash::{ident_json, ident_of, normalize, reviewed_digest, wall_ns, Ident, Manifest, Refusal, MANIFEST_MAX_BYTES, MANIFEST_VERSION};
use crate::settings::Settings;

/// The header's step: a trash manifest has none, so neither guard takes the other's file.
const STEP: &str = "disk";

/// What an apply does with one entry: renamed into the declared trash, or deleted where no rename reaches one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Move,
    Delete,
}

impl Act {
    fn verdict(self) -> &'static str {
        match self { Act::Move => "would-move", Act::Delete => "would-delete" }
    }
}

/// One entry: its class, its real path, what is to be done and its identity when the dry pass read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub class: String,
    pub path: String,
    pub act: Act,
    pub identity: Ident,
    pub bytes: u64,
}

/// One entry the pass leaves because it holds work: named in the plan so that somebody reads it, never acted on.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub class: String,
    pub path: String,
    /// The first work file found in it.
    pub holds: String,
    pub bytes: u64,
}

/// A kept row's verdict.
const KEPT: &str = "kept: holds work";

/// A plan read whole and proven by its digest.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub path: PathBuf,
    pub sha256: String,
    /// When its dry pass started reading (ns since the epoch): a node changed since is not what was planned.
    pub read_at_ns: i128,
    /// How many entries it names as kept.
    pub kept: usize,
    entries: BTreeMap<String, Row>,
}

fn dir(settings: &Settings, global_dir: &Path) -> PathBuf {
    let raw = settings.text("disk.plan_dir");
    if raw.trim().is_empty() { global_dir.join(".state").join("disk-plan") } else { crate::gc_retain::expand_user(raw.trim()) }
}

impl Plan {
    /// The plan of a pass that found nothing: no file, and an apply bound to it touches no entry.
    pub fn empty(read_at_ns: i128) -> Plan {
        Plan { path: PathBuf::new(), sha256: String::new(), read_at_ns, kept: 0, entries: BTreeMap::new() }
    }

    /// Write `rows`, and what is `kept`, as a plan file and read it back by the digest its writer computed.
    pub fn record(settings: &Settings, global_dir: &Path, now: f64, read_at_ns: i128, rows: &[Row], kept: &[Kept]) -> Result<Plan, String> {
        let dir = dir(settings, global_dir);
        let write = || -> io::Result<(PathBuf, String)> {
            let path = crate::gc_trash::pass_file(&dir, now)?;
            let mut out = Manifest::open(&path)?;
            out.row(json!({"kind": "header", "step": STEP, "dry": true, "at": now, "read_at_ns": read_at_ns as i64}))?;
            for r in rows {
                out.row(json!({"kind": "entry", "verdict": r.act.verdict(), "class": r.class, "path": r.path,
                               "identity": ident_json(&r.identity), "bytes": r.bytes}))?;
            }
            for k in kept {
                out.row(json!({"kind": "kept", "verdict": KEPT, "class": k.class, "path": k.path, "holds": k.holds, "bytes": k.bytes}))?;
            }
            out.row_durable(json!({"kind": "totals", "would": rows.len(), "kept": kept.len(), "would_bytes": rows.iter().map(|r| r.bytes).sum::<u64>()}))?;
            Ok((path, out.sha256()))
        };
        let (path, sha256) = write().map_err(|e| format!("the plan cannot be written under {} ({})", dir.display(), crate::py_exc_name(&e)))?;
        prune(&dir, settings.int("disk.plan_keep").max(1) as usize)
            .map_err(|e| format!("the old plans under {} cannot be cleared ({})", dir.display(), crate::py_exc_name(&e)))?;
        Self::read(&path, &sha256).map_err(|r| r.said)
    }

    /// A reviewed plan, as an asked apply names it. A read time still to come proves nothing unchanged, so it is refused.
    pub fn load(path: &Path, sha256: &str) -> Result<Plan, Refusal> {
        let plan = Self::read(path, sha256)?;
        if plan.read_at_ns > wall_ns() {
            return Err(refused(path, "its read time is in the future"));
        }
        Ok(plan)
    }

    fn read(path: &Path, sha256: &str) -> Result<Plan, Refusal> {
        let (bytes, _) = fleetd_infra::fs::read_no_follow(path, MANIFEST_MAX_BYTES, false)
            .map_err(|e| refused(path, &format!("it cannot be read ({})", crate::py_exc_name(&e))))?;
        let sha256 = reviewed_digest(path, &bytes, sha256)?;
        parse(&bytes).map(|(read_at_ns, kept, entries)| Plan { path: path.to_path_buf(), sha256, read_at_ns, kept, entries }).map_err(|why| refused(path, &why))
    }

    /// The row of one entry of `class`, when the plan has one.
    pub fn entry(&self, class: &str, path: &str) -> Option<&Row> {
        self.entries.get(path).filter(|r| r.class == class)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn json(&self) -> Value {
        json!({"manifest": self.path.to_string_lossy(), "sha256": self.sha256, "entries": self.entries.len(), "kept": self.kept})
    }
}

fn refused(path: &Path, why: &str) -> Refusal {
    Refusal { code: "manifest_refused", said: format!("the plan {}: {why}", path.display()) }
}

fn parse(bytes: &[u8]) -> Result<(i128, usize, BTreeMap<String, Row>), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    let (mut read_at, mut kept, mut entries, mut done) = (None, 0usize, BTreeMap::new(), false);
    for (i, line) in text.lines().enumerate() {
        let at = |why: &str| format!("line {}: {why}", i + 1);
        let row: Value = serde_json::from_str(line).map_err(|_| at("not a JSON row"))?;
        if row["v"].as_i64() != Some(MANIFEST_VERSION) {
            return Err(at("another version"));
        }
        if done {
            return Err(at("a row after the totals row"));
        }
        match (row["kind"].as_str().unwrap_or_default(), read_at) {
            ("header", None) => {
                if row["step"] != STEP || row["dry"] != json!(true) {
                    return Err(at("not a dry disk pass's plan"));
                }
                read_at = Some(row["read_at_ns"].as_i64().filter(|n| *n > 0).map(i128::from).ok_or_else(|| at("no read time"))?);
            }
            ("entry", Some(_)) => {
                let act = [Act::Move, Act::Delete].into_iter().find(|a| row["verdict"] == a.verdict()).ok_or_else(|| at("no verdict of a dry pass"))?;
                let path = row["path"].as_str().filter(|p| p.len() > 1 && normalize(Path::new(p)).to_string_lossy() == *p).ok_or_else(|| at("its path is not a plain absolute one"))?;
                let class = row["class"].as_str().ok_or_else(|| at("no class"))?;
                let identity = ident_of(&row["identity"]).ok_or_else(|| at("no identity [dev, ino, mode, size, mtime_ns]"))?;
                let bytes = row["bytes"].as_u64().ok_or_else(|| at("no size"))?;
                let entry = Row { class: class.into(), path: path.into(), act, identity, bytes };
                if entries.insert(path.to_string(), entry).is_some() {
                    return Err(at("its path is listed twice"));
                }
            }
            ("kept", Some(_)) if row["verdict"] == KEPT => kept += 1,
            ("totals", Some(_)) => {
                if row["would"].as_u64() != Some(entries.len() as u64) || row["kept"].as_u64() != Some(kept as u64) {
                    return Err(at("the totals do not count the rows"));
                }
                done = true;
            }
            _ => return Err(at("a row out of its place")),
        }
    }
    match read_at {
        Some(at) if done => Ok((at, kept, entries)),
        _ => Err("no totals row: its dry pass did not finish".into()),
    }
}

/// Keep the newest `keep` plans; a name starts with its pass's UTC stamp, so names sort by age.
// writes: fleet's own
fn prune(dir: &Path, keep: usize) -> io::Result<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name.to_string_lossy().ends_with(".jsonl") {
            names.push(name);
        }
    }
    names.sort();
    for name in names.iter().take(names.len().saturating_sub(keep)) {
        fs::remove_file(dir.join(name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_of(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-gc-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn row(path: &str, act: Act) -> Row {
        Row { class: "tool_caches".into(), path: path.into(), act, identity: (1, 2, 3, 4, 5), bytes: 6 }
    }

    #[test]
    fn a_plan_reads_back_as_written_and_one_changed_byte_refuses_it_whole() {
        let dir = dir_of("whole");
        let settings = Settings::load(&dir);
        let rows = [row("/x/a", Act::Move), row("/x/b", Act::Delete)];
        let plan = Plan::record(&settings, &dir, 1.0e9, 7, &rows, &[]).unwrap();
        assert_eq!((plan.len(), plan.read_at_ns), (2, 7));
        assert_eq!((plan.entry("tool_caches", "/x/a"), plan.entry("tool_caches", "/x/b")), (Some(&rows[0]), Some(&rows[1])));
        assert_eq!(plan.entry("fleet_estate", "/x/a"), None, "an entry is one class's");

        let text = fs::read_to_string(&plan.path).unwrap();
        fs::write(&plan.path, text.replace("/x/b", "/x/c")).unwrap();
        assert_eq!(Plan::load(&plan.path, &plan.sha256).unwrap_err().code, "manifest_digest_mismatch");
        let lines: Vec<&str> = text.lines().collect();
        let twice = [lines[0], lines[1], lines[1], lines[3]].join("\n");
        let later = text.replace("\"read_at_ns\": 7", &format!("\"read_at_ns\": {}", i64::MAX));
        assert_ne!(later, text);
        for (bad, why) in [(lines[..3].join("\n"), "did not finish"), (lines[1..].join("\n"), "out of its place"), (twice, "listed twice"),
                           (text.replace("/x/b", "/x/../b"), "plain absolute"), (text.replace("\"disk\"", "\"other\""), "not a dry disk pass"), (later, "future")] {
            fs::write(&plan.path, &bad).unwrap();
            let got = Plan::load(&plan.path, &fleetd_infra::crypto::sha256_hex(bad.as_bytes())).unwrap_err();
            assert!(got.code == "manifest_refused" && got.said.contains(why), "{why}: {got:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
