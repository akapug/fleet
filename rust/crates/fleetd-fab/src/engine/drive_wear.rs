//! Each solid-state drive's wear on every computer fab runs jobs on, the hub included. The node probe reads it once
//! a day (drive_wear.sh); the store keeps the readings by node (StoreSnapshot.drive_wear), which `fab node status`
//! and the nodes page both show as they are; a drive that would last under node.drive_warn_months at the last
//! week's rate is told of once.

use super::{now_ms, JobEngine};
use crate::store::{JobRecord, StoreSnapshot};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// What the probe runs when a reading is due.
pub(crate) const ASK_SH: &str = concat!(include_str!("../drive_wear_smart.sh"), include_str!("../drive_wear.sh"), "_drive_all\n");
/// The key a row and a document show a computer's readings under: `{asked_ms, read_ms, drives: [..]}`.
pub(crate) const KEY: &str = "drive_wear";
/// The one setting: a drive that would last fewer months than this is told of.
pub(crate) const BAR: &str = "node.drive_warn_months";
pub(crate) const BAR_DEFAULT: u64 = 12;
/// The computer fabd runs on, by its node name.
pub(crate) const HERE: &str = "local";
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// A rate is taken over this long at most, and from this long at least.
const RATE_OVER_MS: u64 = 7 * DAY_MS + DAY_MS / 2;
const RATE_FROM_MS: u64 = 20 * HOUR_MS;

#[derive(Debug, PartialEq)]
pub(crate) struct Read { pub name: String, pub id: String, pub used: Option<u64>, pub written: Option<u64>, pub why: String, pub model: String }

/// The drives a whole answer named; None where it is not whole.
pub(crate) fn parse(stdout: &str) -> Option<Vec<Read>> {
    stdout.lines().any(|l| l == "drive_wear_end").then(|| stdout.lines().filter_map(|line| {
        let mut w = line.strip_prefix("drive_wear ")?.split_whitespace();
        let (name, id, used, written, why) = (w.next()?, w.next()?, w.next()?, w.next()?, w.next()?);
        // The drive's own words are printed on: only plain characters of them.
        let plain = |s: &str| s.chars().filter(|c| c.is_ascii_graphic() || *c == ' ').take(48).collect::<String>();
        Some(Read { name: plain(name), id: plain(id), used: used.parse().ok().filter(|u| *u <= 255), written: written.parse().ok(), why: why.to_owned(), model: plain(&w.collect::<Vec<_>>().join(" ")) })
    }).collect())
}

/// Once a day; after an hour where the asking brought no whole answer, or a drive's wear did not read: what reads it (the
/// root timer of a SATA drive, a release that knows more) may have come since.
pub(crate) fn due(kept: Option<&Value>, now: u64) -> bool {
    let Some(kept) = kept else { return true };
    let at = |k: &str| kept[k].as_u64().unwrap_or(0);
    let unread = kept["drives"].as_array().into_iter().flatten().any(|d| d["used_pct"].is_null());
    now.saturating_sub(at("asked_ms")) >= if at("asked_ms") == at("read_ms") && !unread { DAY_MS } else { HOUR_MS }
}

/// The readings of this computer where it is no node of fab's (one that only holds Fleet and its agents).
pub(crate) fn of_no_node(snap: &StoreSnapshot) -> Option<&Value> { snap.drive_wear.get(HERE).filter(|_| !snap.nodes.contains_key(HERE)) }

/// What is known of a drive whose wear does not read, with the one command that reads it where there is one.
fn not_known(why: &str, drive: &str) -> String {
    match why {
        "virtual" => "it is a virtual drive".to_owned(),
        "usb" => format!("it is on USB: sudo smartctl -A /dev/{drive}"),
        "root" => format!("only root can read a SATA drive: sudo smartctl -A /dev/{drive}"),
        "tool" => format!("smartmontools is not there: sudo apt-get install -y smartmontools, then sudo smartctl -A /dev/{drive}"),
        "mac" => format!("macOS does not tell it: brew install smartmontools, then smartctl -A {drive}"),
        "visit" => format!("Fab only visits this computer and reads nothing of it; on it: smartctl -A {drive} (brew install smartmontools)"),
        "service" => "the udisks2 service did not answer for it: sudo apt install udisks2".to_owned(),
        "counter" => "its maker's wear counter does not move".to_owned(),
        "maker" => format!("Fab does not know this maker's wear counter: sudo smartctl -A /dev/{drive}"),
        _ => "the drive does not say".to_owned(),
    }
}

fn said(used: Option<u64>, rate: Option<f64>, months: Option<u64>, why: &str, drive: &str, counts: bool) -> String {
    let Some(used) = used else { return format!("wear not known: {}", not_known(why, drive)) };
    let rest = match (rate, months) {
        (None, _) if !counts => "TB a day not told: the drive does not say what is written to it".to_owned(),
        (None, _) => "TB a day not told yet: it takes a day of readings".to_owned(),
        (Some(r), Some(m)) if m >= 120 => format!("{r:.1} TB a day, more than 10 years left"),
        (Some(r), Some(m)) => format!("{r:.1} TB a day, about {m} months left"),
        (Some(r), None) => format!("{r:.1} TB a day, months left not told at this little use"),
    };
    format!("{used} % of its life used, {rest}")
}

/// The record after an asking: `reads` None leaves the drives as they were. A drive newly under the bar gets an empty
/// `warn`, which its caller words; one that has a `warn` never gets another.
pub(crate) fn record(was: Option<&Value>, reads: Option<&[Read]>, bar: u64, now: u64) -> Value {
    let mut out = was.cloned().unwrap_or_else(|| json!({ "read_ms": 0, "drives": [] }));
    out["asked_ms"] = json!(now);
    let Some(reads) = reads else { return out };
    let old: Vec<Value> = out["drives"].as_array().cloned().unwrap_or_default();
    let drives: Vec<Value> = reads.iter().map(|r| {
        let was = old.iter().find(|d| d["id"] == r.id.as_str());
        let mut samples: Vec<(u64, u64)> = was.and_then(|d| serde_json::from_value(d["samples"].clone()).ok()).unwrap_or_default();
        if let Some(w) = r.written {
            // A count that went back is another drive or a counter that wrapped: begin anew.
            if samples.last().is_some_and(|s| w < s.1) { samples.clear(); }
            samples.retain(|s| now.saturating_sub(s.0) <= RATE_OVER_MS);
            if samples.last().is_none_or(|s| now.saturating_sub(s.0) >= RATE_FROM_MS) { samples.push((now, w)); }
        }
        let rate = r.written.zip(samples.first()).filter(|(_, s)| now.saturating_sub(s.0) >= RATE_FROM_MS)
            .map(|(w, s)| (w - s.1) as f64 / 1e12 * DAY_MS as f64 / (now - s.0) as f64);
        let months = r.used.zip(r.written).zip(rate).and_then(|((u, w), rate)| crate::fit::months_at(u, w as f64 / 1e12, rate));
        let mut d = json!({ "id": r.id, "name": r.name, "model": r.model, "used_pct": r.used, "written_bytes": r.written,
            "tb_a_day": rate, "months_left": months, "said": said(r.used, rate, months, &r.why, &r.name, r.written.is_some()), "samples": samples });
        match was.and_then(|d| d.get("warn")) {
            Some(warn) => d["warn"] = warn.clone(),
            None if months.is_some_and(|m| m < bar) => d["warn"] = json!({ "at": now / 1000 }),
            None => {}
        }
        d
    }).collect();
    out["drives"] = json!(drives);
    out["read_ms"] = json!(now);
    out
}

/// The kind of work a job was, or else the start of its command.
fn work(job: &JobRecord) -> String {
    let kind = crate::job_kinds::kind_of(job);
    if kind != crate::job_kinds::OTHER { return kind.to_owned(); }
    let shell = job.command.first().is_some_and(|c| c.ends_with("sh")) && job.command.get(1).is_some_and(|f| f.starts_with('-') && f.contains('c'));
    let words: Vec<&str> = if shell { job.command.get(2).map(|s| s.split_whitespace().collect()).unwrap_or_default() } else { job.command.iter().map(String::as_str).collect() };
    let mut said = words.iter().take(2).map(|w| w.rsplit('/').next().unwrap_or(w)).collect::<Vec<_>>().join(" ");
    said.truncate((0..=said.len().min(40)).rev().find(|i| said.is_char_boundary(*i)).unwrap_or(0));
    said
}

/// What these jobs wrote to the drive `name`, by project and kind of work.
#[derive(Default)]
pub(crate) struct Writers { by: BTreeMap<(String, String), u64>, all: u64 }

impl Writers {
    pub(crate) fn add(&mut self, job: &JobRecord, drive: &str) {
        let bytes: u64 = job.extra.get("terminal_resources").and_then(|r| r["drives"].as_array()).into_iter().flatten()
            .filter(|d| d["name"] == drive).filter_map(|d| d["written_bytes"].as_u64()).sum();
        if bytes == 0 { return; }
        *self.by.entry((job.project.clone(), work(job))).or_default() += bytes;
        self.all += bytes;
    }

    /// The largest of them: project, kind, its bytes, all jobs' bytes.
    pub(crate) fn largest(&self) -> Option<(&str, &str, u64, u64)> {
        self.by.iter().max_by_key(|(_, b)| **b).map(|((p, k), b)| (p.as_str(), k.as_str(), *b, self.all))
    }
}

pub(crate) fn warning(node: &str, drive: &Value, writer: Option<(&str, &str, u64, u64)>) -> String {
    let name = drive["name"].as_str().unwrap_or("?");
    let who = match writer {
        Some((project, kind, bytes, all)) => format!("In the last day Fab's jobs wrote {} GB to it, the most by project {project}, {kind} ({} GB).", all / 1_000_000_000, bytes / 1_000_000_000),
        None => "No job of Fab's wrote to it in the last day: something else on that computer does.".to_owned(),
    };
    format!("the drive {name} ({}) of {node} wears out soon: {}. {who} You can: write less there (builds and temporary files in memory), add a second drive for the builds, or plan a new one. See: fab node status {node}",
        drive["model"].as_str().unwrap_or(""), drive["said"].as_str().unwrap_or(""))
}

impl JobEngine {
    /// Read this computer where it is no node: the probe reads every node, and only those.
    pub(crate) fn drives_due_here(&self) -> bool {
        let Ok(guard) = self.lock_store() else { return false };
        let snap = guard.snapshot();
        !snap.nodes.contains_key(HERE) && due(snap.drive_wear.get(HERE), now_ms())
    }

    /// A computer Fab only visits (crate::visit) is never looked at; its drive still stands, not known, with what tells it.
    pub(crate) fn note_visited(&self, host: &str) {
        let asked = self.lock_store().is_ok_and(|g| { let s = g.snapshot(); s.nodes.contains_key(host) && due(s.drive_wear.get(host), now_ms()) });
        if asked { self.note_drives(host, "drive_wear disk0 disk0 - - visit\ndrive_wear_end\n"); }
    }

    /// Take what an asking of HOST brought (its probe's whole answer), and word each new warning.
    pub(crate) fn note_drives(&self, host: &str, answer: &str) {
        let reads = parse(answer);
        let now = now_ms();
        let (next, db, names) = {
            let Ok(guard) = self.lock_store() else { return };
            let snap = guard.snapshot();
            if host != HERE && !snap.nodes.contains_key(host) { return; }
            let bar = self.live_setting(snap, BAR).and_then(Value::as_u64).unwrap_or(BAR_DEFAULT);
            let names: Map<String, Value> = snap.projects.iter().map(|(id, p)| (id.clone(), json!(p.name))).collect();
            (record(snap.drive_wear.get(host), reads.as_deref(), bar, now), guard.finished_db(), names)
        };
        let mut next = next;
        for drive in next["drives"].as_array_mut().into_iter().flatten() {
            if drive["warn"].is_null() || drive["warn"]["text"].is_string() { continue; }
            // Read off the store lock: a day's finished jobs of one computer.
            let mut writers = Writers::default();
            let name = drive["name"].as_str().unwrap_or("").to_owned();
            if let Some((db, root)) = &db {
                if let Err(e) = crate::finished_read::on_node_since(db, root, host, (now / 1000).saturating_sub(86_400) as i64, |job| writers.add(&job, &name)) {
                    eprintln!("fabd: drive wear: {}", e.message);
                }
            }
            let writer = writers.largest().map(|(p, k, b, all)| (names.get(p).and_then(Value::as_str).unwrap_or(p), k, b, all));
            let text = warning(host, drive, writer);
            eprintln!("fabd: {text}");
            drive["warn"]["text"] = json!(text);
            drive["warn"]["notice"] = json!("pending");
        }
        let Ok(mut guard) = self.lock_store() else { return };
        // A warning's delivery may have been recorded meanwhile: the record that stands keeps its own.
        if let Some(stands) = guard.snapshot().drive_wear.get(host).and_then(|k| k["drives"].as_array()) {
            for drive in next["drives"].as_array_mut().into_iter().flatten() {
                if let Some(warn) = stands.iter().find(|d| d["id"] == drive["id"]).and_then(|d| d.get("warn")).filter(|w| w["text"].is_string()) { drive["warn"] = warn.clone(); }
            }
        }
        guard.snapshot_mut().drive_wear.insert(host.to_owned(), next);
        if let Err(e) = guard.commit() { eprintln!("fabd: drive wear of {host} not recorded: {}", e.message); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(used: Option<u64>, written: Option<u64>, why: &str) -> Vec<Read> {
        vec![Read { name: "nvme0n1".into(), id: "S1".into(), used, written, why: why.into(), model: "Maker 2TB".into() }]
    }

    #[test]
    fn a_drive_that_tells_nothing_never_reads_good() {
        let out = "x\ndrive_wear sda S1 - - root Maker SATA\ndrive_wear vda vda - - virtual \ndrive_wear sdb S2 - - counter Lufasnd\ndrive_wear_end\n";
        let reads = parse(out).unwrap();
        assert_eq!(reads.len(), 3);
        let kept = record(None, Some(&reads), 12, DAY_MS);
        for d in kept["drives"].as_array().unwrap() {
            let said = d["said"].as_str().unwrap();
            assert!(said.starts_with("wear not known: ") && !said.contains("good") && d["used_pct"].is_null() && d["months_left"].is_null() && d["warn"].is_null(), "{said}");
        }
        assert_eq!(kept["drives"][0]["said"], "wear not known: only root can read a SATA drive: sudo smartctl -A /dev/sda");
        // A drive not read is asked again within the hour: what reads it may have come meanwhile (the root timer, a release).
        assert!(due(Some(&kept), DAY_MS + HOUR_MS) && !due(Some(&kept), DAY_MS + HOUR_MS / 2));
        let read_whole = record(None, Some(&read(Some(25), Some(7), "-")), 12, DAY_MS);
        assert!(!due(Some(&read_whole), DAY_MS + HOUR_MS) && due(Some(&read_whole), 2 * DAY_MS));
        // A reading cut short is no reading: what was read stands.
        assert_eq!(parse("drive_wear sda S1 25 7 - M\n"), None);
        assert_eq!(record(Some(&kept), None, 12, 2 * DAY_MS)["drives"], kept["drives"]);
    }

    /// What "told once" stands on: the readings and the warning outlive a restart of fabd; and the probe carries the asking.
    #[test]
    fn readings_outlive_a_restart_and_ride_the_node_probe() {
        let dir = std::env::temp_dir().join(format!("fleetd-drive-wear-{}-{}", std::process::id(), now_ms()));
        let cfg = crate::FabConfig::for_dir(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "d").unwrap();
        let kept = json!({ "asked_ms": 5, "read_ms": 5, "drives": [{ "id": "S1", "warn": { "notice": "sent" } }] });
        {
            use crate::store::FabStore;
            let mut store = crate::sqlite_store::SqliteStore::open(&cfg).unwrap();
            store.snapshot_mut().drive_wear.insert(HERE.to_owned(), kept.clone());
            store.commit().unwrap();
        }
        let store = crate::sqlite_store::SqliteStore::open(&cfg).unwrap();
        assert_eq!(crate::store::FabStore::snapshot(&store).drive_wear.get(HERE), Some(&kept));
        let _ = std::fs::remove_dir_all(&dir);

        let runner = crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg);
        let script = crate::node_runner::placement_probe_script(&runner, 0.0, std::time::Duration::from_secs(20), "", true).0;
        // The probe itself needs a whole node; the drive part of it runs here as written.
        assert!(script.contains(ASK_SH) && script.contains("_fab_drain \"$DWFD\""), "the probe asks");
        let out = std::process::Command::new("sh").args(["-uc", ASK_SH]).output().unwrap();
        assert!(parse(&String::from_utf8_lossy(&out.stdout)).is_some(), "a whole answer: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// Without root a SATA drive is read from udisks2; only a maker whose numbers are known, never another's as 0.
    #[test]
    fn a_sata_drive_is_read_without_root_only_for_a_known_maker() {
        let answer = r#"{"type":"a(ysqiiixia{sv})","data":[[[1,"raw-read-error-rate",47,100,100,50,0,1,{}],[173,"attribute-173",51,58,58,10,0,0,{}],[202,"data-address-mark-errors",0,100,100,0,0,1,{}]]]}"#;
        let ask = |model: &str, answer: &str| {
            let script = format!("{}\n_drive_ata \"$1\" \"$2\"", include_str!("../drive_wear.sh"));
            let out = std::process::Command::new("sh").args(["-uc", &script, "sh", model, answer]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        assert_eq!(ask("MTFDDAK512MBF-1A", &answer.replace("[202,", "[902,")), "42 - -");
        assert_eq!(ask("Samsung SSD 870", r#"[[177,"wear-leveling-count",19,93,93,0,41,1,{}],[241,"total-lbas-written",50,99,99,0,335544320,7,{}]]"#), "7 5120000000 -");
        assert_eq!(ask("SanDisk SD8", answer), "- - maker");
        assert_eq!(ask("Samsung SSD 870", "[]"), "- - maker");
        let reads = parse("drive_wear sda S1 42 - - MTFDDAK512MBF-1A\ndrive_wear_end\n").unwrap();
        assert_eq!(record(None, Some(&reads), 12, DAY_MS)["drives"][0]["said"], "42 % of its life used, TB a day not told: the drive does not say what is written to it");
    }

    /// The probe's own functions, with these stand-ins on the PATH; what `run` prints.
    fn asked(tools: &[(&str, &str)], run: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let bin = std::env::temp_dir().join(format!("fleetd-drive-tools-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(&bin).unwrap();
        for (name, body) in tools {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = format!("{}\n_drive_vm() {{ false; }}\n{run}", ASK_SH.trim_end_matches("_drive_all\n"));
        let out = std::process::Command::new("sh").args(["-c", &script]).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
        let _ = std::fs::remove_dir_all(&bin);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// As root a SATA drive is read by the standard counts every maker keeps: one of ours read 0 % used and another 89
    /// % by its makers' own attributes, where they are at 4 % and 10 %.
    #[test]
    fn root_reads_a_sata_drive_by_the_standard_counts() {
        let ask = |lines: &str| asked(&[("id", "echo 0"), ("smartctl", &format!("cat <<'END'\n{lines}\nEND"))], "_drive_wear sdz");
        let attribute = |id: &str, name: &str, value: &str, raw: &str| format!("{id} {name} 0x0032 {value} 001 000 Old_age Always - {raw}");
        let lufasnd = format!("{}\n{}", attribute("177", "Wear_Leveling_Count", "100", "0"), attribute("241", "Total_LBAs_Written", "100", "1580149"));
        let standard = "0x01  0x018  6       477441039  ---  Logical Sectors Written\n0x07  0x008  1               4  ---  Percentage Used Endurance Indicator";
        assert_eq!(ask(&format!("{lufasnd}\n{standard}")), "4 53021002170368 -");
        let hynix = format!("{}\n{}", attribute("177", "Wear_Leveling_Count", "090", "152"), attribute("233", "Media_Wearout_Indicator", "011", "90"));
        assert_eq!(ask(&format!("{hynix}\n0x01  0x018  6     72269442282  ---  Logical Sectors Written\n0x07  0x008  1              10  ---  Percentage Used Endurance Indicator")), "10 37001954448384 -");
        // Without those counts, a wear count that never moved is still no figure.
        assert_eq!(ask(&lufasnd.replace("1580149", "4000000000")), "- - counter");
        assert_eq!(ask(""), "- - silent");
    }

    /// Without root, what the hourly root timer left is read, for this drive and while it is fresh; and a Mac always has a line.
    #[test]
    fn the_root_timers_line_and_a_mac_are_read() {
        let file = std::env::temp_dir().join(format!("fleetd-drive-left-{}-{}", std::process::id(), now_ms()));
        std::fs::write(&file, "sdz 4 53 - \nsdy 9 9 - \n").unwrap();
        let read = |age: &str| asked(&[], &format!("touch -d '{age}' {0}; _drive_timer_file={0}; _drive_wear sdz", file.display()));
        assert_eq!(read("now"), "4 53 -");
        assert_eq!(read("5 hours ago"), "- - root");
        // No smartmontools: the line to install it, not the command that is not there.
        let bare = asked(&[], "_drive_smartctl=/nonexistent; command() { false; }; _drive_wear sdz");
        assert_eq!(bare, "- - tool");
        assert!(not_known("tool", "sda").contains("sudo apt-get install -y smartmontools"));
        let _ = std::fs::remove_file(&file);

        let mac = asked(&[("uname", "echo Darwin"), ("diskutil", "printf '   Device / Media Name:       APPLE SSD\\n'")], "_drive_all");
        assert_eq!(mac, "drive_wear disk0 disk0 - - mac APPLE SSD\ndrive_wear_end");
        let reads = parse(&mac).unwrap();
        assert_eq!(record(None, Some(&reads), 12, DAY_MS)["drives"][0]["said"], "wear not known: macOS does not tell it: brew install smartmontools, then smartctl -A disk0");
    }

    #[test]
    fn a_fast_writer_is_warned_of_once_by_project_and_kind() {
        // 25 % used after 373 TB, then 7.5 TB a day.
        let at = |day: u64, was: Option<&Value>| record(was, Some(&read(Some(25), Some(373_000_000_000_000 + day * 7_500_000_000_000), "-")), 12, (day + 1) * DAY_MS);
        let first = at(0, None);
        assert!(first["drives"][0]["warn"].is_null(), "no rate from one reading");
        let mut second = at(1, Some(&first));
        assert_eq!((second["drives"][0]["months_left"].as_u64(), second["drives"][0]["said"].as_str()), (Some(5), Some("25 % of its life used, 7.5 TB a day, about 5 months left")));
        let mut writers = Writers::default();
        let job: JobRecord = serde_json::from_value(json!({ "job_id": "j", "project": "web", "repo": "r", "submitted_by": "a", "command": ["bash", "-c", "cargo test -p x"],
            "workdir": null, "env": {}, "state": "SUCCEEDED", "min_cores": 1, "max_cores": 1, "allocated_cores": 1, "pin_host": null, "strict": false, "exclude_hosts": [], "land_priority": false,
            "assigned_host": "box", "current_attempt_id": null, "attempt_count": 1, "exit_code": 0, "log_path": null, "artifacts": [], "created_ms": 1, "updated_ms": 1, "finished_ms": 2, "displaced_by": null,
            "terminal_resources": { "drives": [{ "dev": "259:0", "name": "nvme0n1", "written_bytes": 9_000_000_000u64 }] } })).unwrap();
        writers.add(&job, "nvme0n1");
        let text = warning("box", &second["drives"][0], writers.largest());
        assert!(text.contains("project web, cargo test (9 GB)"), "{text}");
        second["drives"][0]["warn"] = json!({ "at": 1, "text": text, "notice": "sent" });
        let third = at(2, Some(&second));
        assert_eq!(third["drives"][0]["warn"], second["drives"][0]["warn"], "told once");
    }
}
