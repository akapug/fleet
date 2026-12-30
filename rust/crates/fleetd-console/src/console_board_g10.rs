//! The four "power down and up" readings on Health, Release tab (`ops_readings::read_release_readings`):

use crate::backing::{PageData, ReadError};
use fleetd_infra::fs::read_no_follow;
use fleetd_seats::fleetdrain;
use fleetd_seats::nodedrain::{self, FAILED};
/// The live seat states: the mending pass's own list, so the gate and the pass go over one.
use fleetd_seats::seatdots::LIVE_SEAT_STATES;
use fleetd_seats::wake::Reader;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

struct Leg {
    label: &'static str,
    bar: &'static str,
    sweep: &'static str,
}

const DRAIN: Leg = Leg {
    label: "a drain before the power-down",
    bar: "before the last power-off, every agent was put to rest and its program ended, and none woke again",
    sweep: "found: rust/crates/fleetd-seats/src/fleetdrain.rs read_latest",
};
const BOOT: Leg = Leg {
    label: "hands-free hub boot",
    bar: "this computer last started and fleet came up with nobody typing anything",
    sweep: "found: rust/crates/fleetd-front/src/phase.rs",
};
const VM: Leg = Leg {
    label: "the release boots in a virtual machine",
    bar: "on an empty test computer with made-up agents, everything came back by itself after a restart and after a power cut",
    sweep: "found: scripts/release-vm-boot",
};
/// Its bar is made at run time from the badge names.
const CULTURE: Leg = Leg { label: "every live seat carries its full fleet culture", bar: "", sweep: "found: rust/crates/fleetd-console/src/seat_card.rs:22" };

impl Leg {
    /// A `why` with no value is UNKNOWN.
    fn say(&self, value: Value, ok: Value, basis: &str, why: Option<String>) -> Value {
        let mut r = json!({"label": self.label, "value": value, "ok": ok, "basis": basis, "bar": self.bar, "leg": true, "sweep": self.sweep});
        if let Some(w) = why {
            r["why"] = json!(w);
        }
        r
    }

    fn unknown(&self, basis: &str, why: String) -> Value {
        self.say(Value::Null, Value::Null, basis, Some(why))
    }
}

/// One receipt: a regular file (never a link) of at most `max` bytes that holds a JSON object. `Ok(None)`: not there.
fn receipt(path: &Path, max: u64) -> Result<Option<Value>, String> {
    let bad = |why: String| Err(format!("receipt {} unreadable: {why}", path.display()));
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return bad("not a regular file".into());
    }
    match crate::backing::read_cached_bounded_bytes(path, max as usize) {
        Err(ReadError::NotFound) => Ok(None),
        Err(e) => bad(e.to_string()),
        Ok(bytes) => match fleetd_infra::json::decode_strict(&bytes) {
            Ok(doc) if doc.is_object() => Ok(Some(doc)),
            Ok(_) => bad("not a JSON object".into()),
            Err(e) => bad(e.to_string()),
        },
    }
}

/// This boot's id and start time.
fn current_boot(proc_root: &Path) -> Result<(String, u64), String> {
    let text = |name: &str, max: u64| {
        let path = proc_root.join(name);
        read_no_follow(&path, max, false)
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|e| format!("current boot unread ({}): {e}", path.display()))
    };
    let id = text("sys/kernel/random/boot_id", 4096)?.trim().to_owned();
    let btime = text("stat", 256 * 1024)?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok());
    match btime {
        Some(btime) if !id.is_empty() => Ok((id, btime)),
        _ => Err(format!("current boot id or btime missing under {}", proc_root.display())),
    }
}

// ------------------------------------------------------------------ the drain

/// Member words that count as parked (fleetdrain.rs drain: rest phase, then exit phase).
const PARKED_RESTS: &[&str] = &["rested", "resting", "retired"];
const PARKED_EXITS: &[&str] = &["exited", "not-running", "self"];
const MAX_BOOT_READY_BYTES: u64 = 64 * 1024;

/// The boot before this one: the boot-ready receipt (one per boot, `<boot_id>.json`) with the latest `btime` before
/// this boot's. Any unreadable receipt is an error, so an older boot is never taken for the last one.
fn prev_boot(global: &Path, btime: u64) -> Result<String, String> {
    let dir = global.join(".state/boot-ready");
    let unread = |e: std::io::Error| format!("boot-ready dir {} unreadable: {e}", dir.display());
    let none = || format!("the boot before this one is not on record under {}", dir.display());
    let mut best: Option<(u64, String)> = None;
    for entry in std::fs::read_dir(&dir).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { none() } else { unread(e) })? {
        let name = entry.map_err(unread)?.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json").filter(|s| *s != "latest") else { continue };
        let doc = receipt(&dir.join(&name), MAX_BOOT_READY_BYTES)?.unwrap_or_default();
        let (Some(id), Some(bt)) = (doc["boot_id"].as_str().filter(|s| *s == stem), doc["btime"].as_u64()) else {
            return Err(format!("boot-ready receipt {name} lacks its boot_id or btime"));
        };
        if bt < btime && best.as_ref().is_none_or(|(b, _)| bt > *b) {
            best = Some((bt, id.to_owned()));
        }
    }
    best.map(|(_, id)| id).ok_or_else(none)
}

/// Everything that keeps a whole-hub drain from being the one before this power-down.
fn drain_faults(m: &fleetdrain::Manifest, cur_boot: &str, prev: &str, btime: u64) -> Vec<String> {
    let bt = btime as f64;
    let mut fails = Vec::new();
    let mut fail = |bad: bool, why: String| if bad { fails.push(why) };
    fail(m.dry, "a dry run, which parks nothing".into());
    fail(m.phase != "done", format!("phase {:?}, not done", m.phase));
    fail(m.scope.is_some(), "a scoped drain, not the whole computer".into());
    match m.boot_id.as_deref().filter(|b| !b.is_empty()) {
        None => fail(true, "the drain's boot is unrecorded".into()),
        Some(b) if b == cur_boot => fail(true, format!("drained on this boot {b:.8}: no power-down since")),
        Some(b) => fail(b != prev, format!("drained on boot {b:.8}, not the boot before this one ({prev:.8}): a later power-down had no drain")),
    }
    fail(!(m.at > 0.0 && m.at < bt), format!("drained at {} is not before this boot began (btime {btime})", m.at));
    if let Some(w) = m.woken_at {
        fail(w <= m.at, format!("woken at {w}, not after the drain at {}", m.at));
        fail(w > m.at && w < bt, format!("woken at {w}, before this boot began (btime {btime}): powered down again with no new drain"));
    }
    // A scoped wake records its time in recalls; one before this boot began woke seats before the power-down.
    for rec in &m.recalls {
        match rec["at"].as_f64() {
            Some(at) => fail(at < bt, format!("seats recalled at {at}, before this boot began (btime {btime})")),
            None => fail(true, "a recall with no time recorded".into()),
        }
    }
    let wake_ran = !m.wake_held.is_empty() || m.members.iter().any(|x| x.wake.is_some());
    fail(
        wake_ran && m.woken_at.is_none() && m.recalls.is_empty(),
        "a wake ran with no time recorded (held): it may have come before the power-down".into(),
    );
    fail(m.members.is_empty(), "no seat in the drain".into());
    let unparked: Vec<String> = m
        .members
        .iter()
        .filter_map(|mem| {
            let rest = mem.rest.as_deref().unwrap_or("-");
            let exit = mem.exit.as_deref();
            // A retired seat runs nothing, so the exit phase leaves it without an exit word.
            let parked = PARKED_RESTS.contains(&rest)
                && (exit.is_some_and(|e| PARKED_EXITS.contains(&e)) || (rest == "retired" && exit.is_none()));
            (!parked).then(|| format!("{}: rest={rest} exit={}", mem.seat, exit.unwrap_or("-")))
        })
        .collect();
    fail(!unparked.is_empty(), format!("not parked: {}", unparked.join(", ")));
    let held: Vec<String> = m.held.iter().map(|h| format!("{}: {}", h.seat.as_deref().unwrap_or("fleet"), h.why)).collect();
    fail(!held.is_empty(), format!("held: {}", held.join("; ")));
    fails
}

/// Worker machines' node-drain receipts (`<global>/.state/node-drain/<node>/latest.json`), as one line of detail.
fn worker_receipts(global: &Path) -> String {
    let dir = global.join(".state").join(nodedrain::DIR);
    let unread = |why: String| format!("worker receipts UNKNOWN (node-drain dir {} {why})", dir.display());
    let entries = match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "no worker receipts".to_owned(),
        Ok(meta) if !meta.is_dir() => return unread("is not a regular directory".into()),
        _ => match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return unread(format!("unreadable: {e}")),
        },
    };
    let mut names: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|e| {
            let kind = e.file_type().ok()?;
            (kind.is_dir() || kind.is_symlink()).then(|| (e.file_name().to_string_lossy().into_owned(), kind.is_dir()))
        })
        .collect();
    names.sort();
    let (mut records, mut failed, mut errors) = (Vec::new(), Vec::new(), 0usize);
    for (node, is_dir) in names {
        if !is_dir || !nodedrain::valid_node(&node) {
            errors += 1;
            continue;
        }
        match nodedrain::read_latest(global, &node) {
            Reader::Absent => {}
            Reader::Unknown(_) => errors += 1,
            Reader::Read(m) => {
                records.push(format!("{} epoch {} ({})", m.node, m.epoch, m.phase));
                failed.extend(m.members.iter().filter(|x| x.state == FAILED).map(|x| {
                    let why = x.why.as_deref().filter(|w| !w.is_empty()).map(|w| format!(" ({w})")).unwrap_or_default();
                    format!("{node}/{}{why}", x.seat)
                }));
            }
        }
    }
    let mut out = if records.is_empty() { "no worker receipts".to_owned() } else { format!("worker receipts: {}", records.join(", ")) };
    if !failed.is_empty() {
        out.push_str(&format!("; worker FAILED members: {}", failed.join(", ")));
    }
    if errors > 0 {
        out.push_str(&format!("; {errors} worker custody error(s)"));
    }
    crate::render::clip(&out, 600)
}

pub(crate) fn drain_reading(global: &Path, proc_root: &Path) -> Value {
    let latest = fleetdrain::latest_path(global);
    let proc = proc_root.display();
    let basis = format!("{} + <epoch>.json (fleetd-seats fleetdrain::read_latest) vs {proc}/sys/kernel/random/boot_id and {proc}/stat btime", latest.display());
    let hub = read_no_follow(&proc_root.join("sys/kernel/hostname"), 256, false)
        .ok()
        .map(|(b, _)| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(name unread)".to_owned());
    let failed = |said: String, why: String| {
        let value = format!("computer {hub}: {said}; {}", worker_receipts(global));
        DRAIN.say(json!(value), json!(false), &basis, Some(why))
    };
    let read = match fleetdrain::read_latest(global) {
        Reader::Absent => {
            let why = format!("never run: no receipt of a whole-computer drain at {}", latest.display());
            Ok(failed(why.clone(), why))
        }
        Reader::Unknown(why) => Err(format!("drain custody UNKNOWN: {why}")),
        Reader::Read(m) => current_boot(proc_root).and_then(|(cur, btime)| {
            let fails = drain_faults(&m, &cur, &prev_boot(global, btime)?, btime);
            Ok(if fails.is_empty() {
                let value = format!(
                    "computer {hub}: fleet drain epoch {} by {} ({} seats parked, boot {:.8}) before the power-down that began boot {cur:.8}; {}",
                    m.epoch,
                    m.by,
                    m.members.len(),
                    m.boot_id.as_deref().unwrap_or("?"),
                    worker_receipts(global),
                );
                DRAIN.say(json!(value), json!(true), &basis, None)
            } else {
                let why = crate::render::clip(&fails.join("; "), 900);
                failed(format!("fleet drain epoch {} FAILS: {why}", m.epoch), why)
            })
        }),
    };
    let mut r = read.unwrap_or_else(|why| DRAIN.unknown(&basis, why));
    r["hub"] = json!(hub);
    r
}

// ------------------------------------------------------------------ the boot

#[derive(Deserialize)]
struct BootReady {
    schema_version: u64,
    boot_id: String,
    btime: u64,
    uptime_s: f64,
    crypttab_absent: bool,
    linger_enabled: bool,
    hands_free: bool,
    ok: bool,
}

pub(crate) fn boot_reading(global: &Path, proc_root: &Path) -> Value {
    let latest = global.join(".state/boot-ready/latest.json");
    let basis = latest.display().to_string();
    let read = receipt(&latest, MAX_BOOT_READY_BYTES).and_then(|doc| {
        let Some(doc) = doc else {
            let why = format!("never run: no boot-ready receipt at {basis}");
            return Ok(BOOT.say(json!(why), json!(false), &basis, Some(why.clone())));
        };
        let r: BootReady = serde_json::from_value(doc).map_err(|e| format!("boot-ready receipt ({basis}): {e}"))?;
        if r.schema_version != 1 {
            return Err(format!("boot-ready receipt schema_version {}, want 1", r.schema_version));
        }
        let (cur, btime) = current_boot(proc_root)?;
        let (boot, uptime) = (crate::render::clip(&r.boot_id, 8), r.uptime_s);
        let (crypt, linger) = (r.crypttab_absent, r.linger_enabled);
        let fail = |value: String, why: String| BOOT.say(json!(value), json!(false), &basis, Some(why));
        if r.boot_id != cur || r.btime != btime {
            let why = format!("STALE: receipt boot_id {boot} (btime {}) does not match current boot {cur:.8} (btime {btime})", r.btime);
            return Ok(fail(why.clone(), why));
        }
        if !(r.hands_free && r.ok && crypt && linger) {
            let facts = format!("(crypttab_absent={crypt}, linger_enabled={linger}, hands_free={}, ok={})", r.hands_free, r.ok);
            return Ok(fail(
                format!("FAIL: boot {boot} ready at uptime {uptime:.1}s not hands-free {facts}"),
                format!("FAIL: boot {boot} not hands-free {facts}"),
            ));
        }
        let value = format!("PASS: ready at uptime {uptime:.1}s, boot {boot} (crypttab_absent={crypt}, linger_enabled={linger})");
        Ok(BOOT.say(json!(value), json!(true), &basis, None))
    });
    read.unwrap_or_else(|why| BOOT.unknown(&basis, why))
}

// ------------------------------------------------------------------ the culture

fn clean_word(s: &str) -> String {
    let word = ["ge", "n5"].concat();
    s.replace(&format!("{word}-"), "").replace(&word, "")
}

pub(crate) fn culture_reading(seats_page: Option<&PageData>) -> Value {
    let bar = "no running agent shows a red mark; a yellow one is said and fails nothing";
    let basis = "in-process console seat cards (BackingStore::read_seats_stated; badges from fleetd-console seat_card::TRAITS)";
    let say = |value: Value, ok: Value, why: Option<String>| {
        let mut r = CULTURE.say(value, ok, basis, why);
        r["bar"] = json!(bar);
        r
    };
    let records = match seats_page {
        None => Err("console seat cards not read this pass"),
        Some(page) if page.state != "ok" => {
            Err(page.sources.iter().find_map(|s| s.why.as_deref()).filter(|w| !w.is_empty()).unwrap_or("console seat cards unread"))
        }
        Some(page) => page.facts.get("records").and_then(Value::as_array).ok_or("console seat cards missing records array"),
    };
    let records = match records {
        Ok(records) => records,
        Err(why) => return say(Value::Null, Value::Null, Some(why.to_owned())),
    };

    let total = records.len();
    let mut live_n = 0usize;
    let mut red_lines = Vec::new();
    let mut yellow_lines = Vec::new();
    let mut bare = Vec::new();

    for rec in records {
        let Some(obj) = rec.as_object() else { continue };
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
        if !LIVE_SEAT_STATES.contains(&state) || crate::pages_people_trace::is_inactive(state) {
            continue;
        }
        live_n += 1;
        let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("?");
        let family = obj.get("family").and_then(Value::as_str).unwrap_or("?");
        let Some(traits) = obj.get("traits").and_then(Value::as_object).filter(|m| !m.is_empty()) else {
            bare.push(seat.to_owned());
            continue;
        };
        let mut keys: Vec<&String> = traits.keys().collect();
        keys.sort();
        let mut bad = Vec::new();
        let mut yellow = Vec::new();
        for key in keys {
            if let Some(v) = traits.get(key).and_then(Value::as_object) {
                let said = || format!("{key} ({})", crate::render::clip(v.get("detail").and_then(Value::as_str).unwrap_or(""), 80));
                match v.get("color").and_then(Value::as_str) {
                    Some("red") => bad.push(said()),
                    Some("yellow") => yellow.push(said()),
                    _ => {}
                }
            }
        }
        if !yellow.is_empty() {
            yellow_lines.push(format!("{seat} [{state}, {family}]: {}", yellow.join("; ")));
        }
        if !bad.is_empty() {
            red_lines.push(format!("{seat} [{state}, {family}]: {}", bad.join("; ")));
        }
    }

    let (ok, why) = if !red_lines.is_empty() {
        (json!(false), Some(format!("RED: {}", crate::render::clip(&red_lines.join(" | "), 900))))
    } else if !bare.is_empty() {
        (Value::Null, Some(format!("no badges for {}", bare.join(", "))))
    } else if live_n == 0 {
        (Value::Null, Some("the console lists no live seat".to_owned()))
    } else {
        (json!(true), None)
    };
    let mut summary = format!(
        "{live_n} live seats of {total}: {} with a red badge, {} with a yellow badge{}",
        red_lines.len(),
        yellow_lines.len(),
        if bare.is_empty() { String::new() } else { format!("; {} without badges", bare.len()) }
    );
    // Yellow is said and never fails the leg: a name its owner keeps is yellow for good.
    for (word, lines) in [("RED", &red_lines), ("YELLOW", &yellow_lines)] {
        if !lines.is_empty() {
            summary.push_str(&format!(". {word}: {}", crate::render::clip(&clean_word(&lines.join(" | ")), 900)));
        }
    }
    // The page names the agents; each mark's own name and detail stay in ?format=json ("value").
    let mut plain = format!("{live_n} agent{} running: {} marked red, {} marked yellow", if live_n == 1 { "" } else { "s" }, red_lines.len(), yellow_lines.len());
    for (word, lines) in [("Red", &red_lines), ("Yellow", &yellow_lines)] {
        let names: Vec<&str> = lines.iter().filter_map(|l| l.split_once(' ').map(|(seat, _)| seat)).collect();
        if !names.is_empty() { plain.push_str(&format!(". {word}: {}", names.join(", "))); }
    }
    if !bare.is_empty() { plain.push_str(&format!(". No marks read for {}", bare.join(", "))); }
    if !red_lines.is_empty() || !yellow_lines.is_empty() { plain.push_str(". An agent's page under Agents says which mark and why."); }
    let mut r = say(json!(clean_word(&summary)), ok, why.map(|w| clean_word(&w)));
    r["plain"] = json!(clean_word(&plain));
    r
}

// ------------------------------------------------------------------ the boot in a virtual machine

/// Where a release's boot in a virtual machine is filed (fleetd-release `proofs::VM_BOOT_DIR`).
const VM_BOOT_DIR: &str = ".state/release-vm-boot";
const VM_BOOT_MAX_BYTES: u64 = 256 * 1024;
pub(crate) const VM_BOOT_MAX_AGE_KEY: &str = "goal.bar.vm_boot_max_age_h";

/// The newest finished boot in a virtual machine (scripts/release-vm-boot) that speaks for the live release. The
/// proofs pass starts one per release once it is live, but releases can follow each other faster than one runs, so a
/// receipt of a release the live one descends from (`under`) counts too, for [`VM_BOOT_MAX_AGE_KEY`] hours. The live
/// release's own green has no age: nothing boots it a second time. A red counts at any age until a newer green. A receipt
/// that does not read, or whose release cannot be placed, is no proof and hides the older ones.
pub(crate) fn read_vm_boot(global: &Path, live: Option<&str>, max_age_h: f64, now: f64, under: &dyn Fn(&str, &str) -> Result<bool, String>) -> Value {
    let said = newest_vm_boot(global, live, max_age_h, now, under);
    let keyed = |r: Value| crate::ops_readings::keyed(r, VM_BOOT_MAX_AGE_KEY, json!(max_age_h));
    let path = said["path"].as_str().unwrap_or("");
    if said["ok"].is_null() {
        let mut r = keyed(VM.unknown(path, said["why"].as_str().unwrap_or("no_sensor: unread").to_owned()));
        if let Some(plain) = said.get("plain") { r["plain"] = plain.clone(); }
        return r;
    }
    let words = |key: &str| said[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
    let (release, live) = (said["release"].as_str().unwrap_or("?"), said["live"].as_str().unwrap_or("?"));
    let whose = if release == live { "the live one".to_owned() } else { format!("which live {live:.12} descends from") };
    let of = format!("release {release:.12}, {whose}, ended {:.1} h ago, {}", said["age_h"].as_f64().unwrap_or(f64::NAN), said["job"].as_str().unwrap_or("no job named"));
    if said["ok"] == json!(true) {
        let value = format!("PASS: it came back after a reboot and after a power cut ({of}). A virtual machine does not show: {}", words("not_shown"));
        return keyed(VM.say(json!(value), json!(true), path, None));
    }
    keyed(VM.say(json!(format!("FAIL: {} ({of})", words("issues"))), json!(false), path, Some(words("issues"))))
}

fn newest_vm_boot(global: &Path, live: Option<&str>, max_age_h: f64, now: f64, under: &dyn Fn(&str, &str) -> Result<bool, String>) -> Value {
    let dir = global.join(VM_BOOT_DIR);
    let unread = |path: &Path, why: String| json!({"path": path.display().to_string(), "why": why});
    let is_sha = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let Some(live) = live.filter(|s| is_sha(s)) else {
        return unread(&dir, "no_sensor: the live release does not read".into());
    };
    let names = match std::fs::read_dir(&dir).and_then(|d| d.map(|e| e.map(|e| e.path())).collect::<Result<Vec<_>, _>>()) {
        Ok(names) => names,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return unread(&dir, format!("{}: {e}", dir.display())),
    };
    let mut receipts: Vec<(f64, String, std::path::PathBuf, Result<Value, String>)> = names.into_iter().filter_map(|path| {
        let sha = path.file_name()?.to_str()?.strip_suffix(".json").filter(|s| is_sha(s))?.to_owned();
        let doc = receipt(&path, VM_BOOT_MAX_BYTES).and_then(|doc| {
            doc.filter(|d| d["schema_version"] == json!(1) && d["release"] == json!(sha) && d["at"].as_f64().is_some_and(|at| at <= now + 60.0))
                .ok_or_else(|| "not that release's receipt (schema_version 1) with an end that is past".to_owned())
        });
        // The file is written when the run ends, so one that does not read stands at its own time.
        let written = || std::fs::symlink_metadata(&path).and_then(|m| m.modified()).ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(f64::INFINITY, |d| d.as_secs_f64());
        let at = doc.as_ref().ok().and_then(|d| d["at"].as_f64()).unwrap_or_else(written);
        Some((at, sha, path, doc))
    }).collect();
    receipts.sort_by(|x, y| y.0.total_cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
    let (mut too_old, mut elsewhere): (Option<Value>, usize) = (None, 0);
    for (at, sha, path, doc) in receipts {
        match if sha == live { Ok(true) } else { under(&sha, live) } {
            Ok(true) => {}
            Ok(false) => { elsewhere += 1; continue }
            Err(e) => return too_old.unwrap_or_else(|| unread(&path, format!("whether release {live:.12} descends from {sha:.12}, booted last, is not read: {e}"))),
        }
        let mut said = match doc {
            Ok(doc) => judge_vm_boot(&doc),
            Err(why) => return too_old.unwrap_or_else(|| unread(&path, format!("{}: {why}", path.display()))),
        };
        let age_h = (now - at).max(0.0) / 3600.0;
        said["path"] = json!(path.display().to_string());
        said["age_h"] = json!(age_h);
        said["live"] = json!(live);
        if said["ok"] != json!(true) {
            return too_old.unwrap_or(said);
        }
        if sha == live || age_h <= max_age_h {
            return said;
        }
        if too_old.is_none() {
            said["ok"] = json!(false);
            said["issues"] = json!([format!("no boot in time: the newest green one ended {age_h:.1} h ago, over {max_age_h} h")]);
            too_old = Some(said);
        }
    }
    too_old.unwrap_or_else(|| {
        let mut said = unread(&dir, format!(
            "no_sensor: neither release {live:.12} nor one it descends from has a boot in a virtual machine on file yet, {elsewhere} of other releases left out (journalctl --user -u fleet-release-vm-boot)"));
        said["plain"] = json!("not read: neither this version nor an earlier one has been started on an empty computer yet");
        said
    })
}

/// One receipt's own verdict. One whose planted broken unit did not turn it red is no proof.
fn judge_vm_boot(doc: &Value) -> Value {
    let starts = doc["starts"].as_array().map(Vec::as_slice).unwrap_or_default();
    let back = |name: &str| starts.iter().any(|s| s["start"] == json!(name) && s["back"] == json!(true));
    let mut issues: Vec<String> = doc["error"].as_str().map(|e| format!("it stopped: {}", crate::render::clip(e, 300))).into_iter().collect();
    for start in starts.iter().filter(|s| s["back"] != json!(true)) {
        let errors: Vec<&str> = start["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).take(3).collect();
        issues.push(format!("after {} it did not come back: {}", start["start"].as_str().unwrap_or("a start"), crate::render::clip(&errors.join("; "), 300)));
    }
    issues.extend(["reboot", "power"].iter().filter(|n| !starts.iter().any(|s| s["start"] == json!(n))).map(|n| format!("no {n} start on file")));
    if doc["planted"]["red"] != json!(true) {
        issues.push("the broken unit planted last did not turn it red, so its greens say nothing".into());
    }
    let ok = doc["ok"] == json!(true) && issues.is_empty() && back("reboot") && back("power");
    json!({"ok": ok, "release": doc["release"], "job": doc["job"], "not_shown": doc["not_shown"], "issues": issues})
}

#[cfg(test)]
mod tests {
    use crate::backing::PageData;
    use fleetd_seats::fleetdrain;
    use fleetd_seats::nodedrain::{self, Manifest, Member, DRAINED, FAILED, MANIFEST_V};
    use serde_json::{json, Map, Value};
    use std::path::{Path, PathBuf};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g5b-g10-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn manifest(node: &str, gen: &str, phase: &str, members: Vec<Member>) -> Manifest {
        Manifest {
            v: MANIFEST_V, node: node.to_owned(), gen: gen.to_owned(), epoch: nodedrain::epoch_of(node, gen),
            because: "hub reboot".to_owned(), by: "ops-seat".to_owned(), at: 1_797_200_000.0, phase: phase.to_owned(),
            force: false, return_by: None, opened: None, held: None, members, stayed: Default::default(),
        }
    }

    fn leg1(global: &Path, proc_root: &Path) -> Value {
        super::drain_reading(global, proc_root)
    }

    #[test]
    fn gate10_worker_node_drain_receipt_alone_does_not_pass_leg1() {
        let root = tmp("drain-worker-only");
        let (global, proc_root) = (root.join("global"), root.join("proc"));
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        nodedrain::write(&global, &manifest("worker-a", "w1", DRAINED, vec![])).unwrap();
        let leg = leg1(&global, &proc_root);
        assert!(leg["ok"] == json!(false) && leg["value"].as_str().unwrap().contains("worker receipts: worker-a"), "{leg}");
        let member = Member { seat: "fleet-alpha".into(), state: FAILED.into(), why: Some("waiter not armed".into()), ..Default::default() };
        nodedrain::write(&global, &manifest("worker-a", "w2", DRAINED, vec![member])).unwrap();
        put(&global.join(".state/node-drain/worker-b/latest.json"), "{cut");
        let leg = leg1(&global, &proc_root);
        let value = leg["value"].as_str().unwrap();
        assert!(leg["ok"] == json!(false) && value.contains("fleet-alpha") && value.contains("1 worker custody error"), "{leg}");
    }

    const CUR_BOOT: &str = "abcdef12-3456-7890-abcd-ef1234567890";
    const PREV_BOOT: &str = "11111111-2222-3333-4444-555555555555";
    const OLD_BOOT: &str = "99999999-2222-3333-4444-555555555555";
    const CUR_BTIME: u64 = 1_797_245_000;

    fn parked(seat: &str, rest: &str, exit: &str) -> fleetdrain::Member {
        fleetdrain::Member {
            seat: seat.to_owned(), session: Some(format!("{seat}-session")), live: exit == "exited",
            rest: Some(rest.to_owned()), exit: Some(exit.to_owned()),
            ..Default::default()
        }
    }

    /// A done, non-dry whole-hub drain written on the boot before this one, every seat rested or exited.
    fn hub_drain(tag: &str) -> fleetdrain::Manifest {
        fleetdrain::Manifest {
            v: fleetdrain::MANIFEST_V, epoch: format!("owner-{tag}"), by: "owner".into(), because: "hub power-down".into(),
            at: CUR_BTIME as f64 - 600.0, kind: "drain".into(), boot_id: Some(PREV_BOOT.into()), phase: "done".into(),
            members: vec![parked("fleet-alpha", "rested", "exited"), parked("fleet-beta", "resting", "not-running"), parked("owner", "rested", "self")],
            ..Default::default()
        }
    }

    /// Boot-ready receipts on record: an older boot, the boot before this one, and this boot.
    fn plant_boot_history(global: &Path) {
        for (id, bt) in [(OLD_BOOT, CUR_BTIME - 86_400), (PREV_BOOT, CUR_BTIME - 3_600), (CUR_BOOT, CUR_BTIME)] {
            put(&global.join(format!(".state/boot-ready/{id}.json")), &boot_ready_doc(1, id, bt, 12.5, (true, true, true, true)));
        }
    }

    const VM_NOW: f64 = 1_800_000_000.0;

    fn vm_start(name: &str, back: bool) -> Value {
        json!({"start": name, "back": back, "errors": if back { json!([]) } else { json!(["a failed unit: x"]) }})
    }

    /// A receipt of `release` that ended `h` hours before [`VM_NOW`].
    fn vm_receipt(release: &str, h: f64, green: bool) -> Value {
        json!({"schema_version": 1, "release": release, "job": "job_1", "ok": green, "error": null, "at": VM_NOW - h * 3600.0,
            "starts": [vm_start("reboot", true), vm_start("power", green)], "planted": {"red": true}, "not_shown": ["its firmware"]})
    }

    fn vm_file(root: &Path, receipt: &Value) -> PathBuf {
        let path = root.join(super::VM_BOOT_DIR).join(format!("{}.json", receipt["release"].as_str().unwrap()));
        put(&path, &receipt.to_string());
        path
    }

    /// Live is `b…`; it descends from `a…` and `c…`, not from `d…`; git does not answer for `e…`.
    fn vm_read(root: &Path) -> Value {
        let under = |sha: &str, _: &str| match &sha[..1] { "a" | "c" => Ok(true), "d" => Ok(false), _ => Err("git: no such commit".to_owned()) };
        super::read_vm_boot(root, Some(&"b".repeat(40)), 6.0, VM_NOW, &under)
    }

    /// A receipt of the release named by forty of `c`.
    fn vm_put(root: &Path, c: &str, h: f64, green: bool) {
        vm_file(root, &vm_receipt(&c.repeat(40), h, green));
    }

    // danger: release: a boot of long ago says nothing of the release that is live now.
    #[test]
    fn gate10_vm_boot_of_an_earlier_release_counts_for_six_hours_and_not_longer() {
        let root = tmp("vm-boot-age");
        vm_put(&root, "a", 5.9, true);
        let r = vm_read(&root);
        assert!(r["ok"] == json!(true) && r["value"].as_str().unwrap().contains("descends from"), "{r}");
        vm_put(&root, "a", 6.1, true);
        let r = vm_read(&root);
        assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains("ended 6.1 h ago"), "{r}");
        // The live release's own green, older still, is about exactly what is live.
        vm_put(&root, "b", 9.0, true);
        assert_eq!(vm_read(&root)["ok"], json!(true));
    }

    // danger: release: a release the live one does not hold says nothing of it.
    #[test]
    fn gate10_vm_boot_of_a_release_the_live_one_does_not_descend_from_counts_for_nothing() {
        let root = tmp("vm-boot-elsewhere");
        vm_put(&root, "d", 0.5, true);
        let r = vm_read(&root);
        assert!(r["ok"].is_null() && r["why"].as_str().unwrap().contains("1 of other releases left out"), "{r}");
        vm_put(&root, "a", 1.0, true);
        assert_eq!(vm_read(&root)["ok"], json!(true));
        // Its red is no news of the live one either, and one that git cannot place hides what is older.
        vm_put(&root, "d", 0.5, false);
        assert_eq!(vm_read(&root)["ok"], json!(true));
        vm_put(&root, "e", 0.5, true);
        let r = vm_read(&root);
        assert!(r["ok"].is_null() && r["why"].as_str().unwrap().contains("no such commit"), "{r}");
    }

    // danger: release: an older green would hide the release that did not come back.
    #[test]
    fn gate10_vm_boot_red_counts_at_once_and_stands_until_a_newer_green() {
        let root = tmp("vm-boot-red");
        vm_put(&root, "a", 3.0, true);
        vm_put(&root, "c", 2.0, false);
        let r = vm_read(&root);
        assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains("after power it did not come back"), "{r}");
        vm_put(&root, "a", 40.0, true);
        vm_put(&root, "c", 30.0, false);
        assert_eq!(vm_read(&root)["ok"], json!(false), "a red has no age");
        vm_put(&root, "b", 31.0, true);
        assert_eq!(vm_read(&root)["ok"], json!(false), "the live release's own green is older than the red");
        vm_put(&root, "b", 1.0, true);
        assert_eq!(vm_read(&root)["ok"], json!(true));
    }

    // danger: release: a run that did not end well, or did not catch the planted fault, is no proof.
    #[test]
    fn gate10_vm_boot_passes_only_with_both_starts_back_and_the_planted_fault_red() {
        let root = tmp("vm-boot");
        let read = || vm_read(&root);
        let missing = read();
        assert!(missing["ok"].is_null() && missing["why"].as_str().unwrap().contains("on file yet"), "{missing}");
        let (start, good) = (vm_start, vm_receipt(&"b".repeat(40), 1.0, true));
        let path = vm_file(&root, &good);
        let r = read();
        assert_eq!(r["ok"], json!(true), "{r}");
        assert!(["job_1", "does not show: its firmware"].iter().all(|w| r["value"].as_str().unwrap().contains(w)), "{r}");
        for (key, value, says) in [
            ("starts", json!([start("reboot", true)]), "no power start"),
            ("starts", json!([start("reboot", true), start("power", false)]), "after power it did not come back: a failed unit: x"),
            ("planted", json!({"red": false}), "did not turn it red"),
            ("planted", Value::Null, "did not turn it red"),
            ("error", json!("no machine"), "it stopped: no machine"),
            ("ok", json!(false), ""),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            put(&path, &bad.to_string());
            let r = read();
            assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains(says), "{key} {says}: {r}");
        }
        let mut other = good.clone();
        other["release"] = json!("a".repeat(40));
        put(&path, &other.to_string());
        assert!(read()["ok"].is_null(), "another release's receipt under this one's name");
    }

    #[test]
    fn gate10_hub_drain_before_last_power_down_passes_and_names_the_hub() {
        let root = tmp("hub-drain-pass");
        let (global, proc_root) = (root.join("global"), root.join("proc"));
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        plant_boot_history(&global);
        put(&proc_root.join("sys/kernel/hostname"), "hub-test\n");
        // Woken or recalled on this boot (after the power-up) still reads as the drain before the last power-down, and
        // a retired seat runs nothing: rest retired with no exit word is parked.
        let mut woken = hub_drain("p2");
        woken.woken_at = Some(CUR_BTIME as f64 + 60.0);
        let mut recalled = hub_drain("p4");
        recalled.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner", "at": CUR_BTIME as f64 + 30.0}));
        recalled.members[0].wake = Some("woken".into());
        let mut retired = hub_drain("p3");
        retired.members.push(fleetdrain::Member { seat: "fleet-old".into(), rest: Some("retired".into()), ..Default::default() });
        for m in [hub_drain("p1"), woken, recalled, retired] {
            fleetdrain::write_manifest(&global, &m, true).unwrap();
            let leg = leg1(&global, &proc_root);
            let value = leg["value"].as_str().unwrap_or("");
            assert!(leg["ok"] == json!(true) && value.contains("hub-test") && value.contains(&m.epoch), "{leg}");
        }
    }

    #[test]
    fn gate10_hub_drain_fails_closed_on_every_unfit_receipt() {
        let root = tmp("hub-drain-fail");
        let global = root.join("global");
        let proc_root = root.join("proc");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        plant_boot_history(&global);
        put(&proc_root.join("sys/kernel/hostname"), "hub-test\n");

        // Absent: never run.
        let leg = leg1(&global, &proc_root);
        assert_eq!(leg["ok"], json!(false), "no hub drain receipt must FAIL: {leg}");
        assert!(leg["value"].as_str().unwrap_or("").contains("never run"), "{leg}");

        let bad_member = |rest: &str, exit: &str| {
            let mut m = hub_drain("x");
            m.members.push(parked("fleet-gamma", rest, exit));
            m
        };
        let cases: Vec<(&str, fleetdrain::Manifest)> = vec![
            ("dry run", { let mut m = hub_drain("x"); m.dry = true; m }),
            ("phase exits", { let mut m = hub_drain("x"); m.phase = "exits".into(); m }),
            ("same boot", { let mut m = hub_drain("x"); m.boot_id = Some(CUR_BOOT.into()); m }),
            ("boot unrecorded", { let mut m = hub_drain("x"); m.boot_id = None; m }),
            // Drained and woken on an older boot, powered down again undrained, then woken again on this boot: the
            // repeat wake stamps woken_at on this boot, so only the drain's boot names the gap.
            ("older boot, rewoken now", { let mut m = hub_drain("x"); m.boot_id = Some(OLD_BOOT.into()); m.at = (CUR_BTIME - 86_000) as f64; m.woken_at = Some(CUR_BTIME as f64 + 60.0); m }),
            ("recalled before btime", { let mut m = hub_drain("x"); m.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner", "at": CUR_BTIME as f64 - 60.0})); m }),
            ("recall untimed", { let mut m = hub_drain("x"); m.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner"})); m }),
            ("wake held untimed", { let mut m = hub_drain("x"); m.wake_held.push(fleetdrain::HeldEntry { seat: Some("fleet-alpha".into()), why: "x".into() }); m }),
            ("at after btime", { let mut m = hub_drain("x"); m.at = CUR_BTIME as f64 + 1.0; m }),
            ("woken before btime", { let mut m = hub_drain("x"); m.woken_at = Some(CUR_BTIME as f64 - 60.0); m }),
            ("woken before the drain", { let mut m = hub_drain("x"); m.woken_at = Some(m.at - 1.0); m }),
            ("scoped", { let mut m = hub_drain("x"); m.scope = Some(json!({"seat": ["fleet-alpha"]})); m }),
            ("no members", { let mut m = hub_drain("x"); m.members.clear(); m }),
            ("held entry", { let mut m = hub_drain("x"); m.held.push(fleetdrain::HeldEntry { seat: Some("fleet-alpha".into()), why: "x".into() }); m }),
            ("held-busy", bad_member("rested", "held-busy")),
            ("rest held", bad_member("held", "exited")),
            ("rest unvisited", { let mut m = hub_drain("x"); m.members.push(fleetdrain::Member { seat: "fleet-gamma".into(), ..Default::default() }); m }),
        ];
        for (i, (name, mut m)) in cases.into_iter().enumerate() {
            m.epoch = format!("owner-f{i}");
            fleetdrain::write_manifest(&global, &m, true).unwrap();
            let leg = leg1(&global, &proc_root);
            assert_eq!(leg["ok"], json!(false), "{name}: must FAIL: {leg}");
        }

        // Unknown custody: never PASS, reads UNKNOWN with a why.
        let latest = global.join("fleet_drain/latest.json");
        let assert_unknown = |name: &str| {
            let leg = leg1(&global, &proc_root);
            assert!(leg["ok"].is_null() && !leg["why"].as_str().unwrap_or("").is_empty(), "{name}: must be UNKNOWN: {leg}");
        };
        put(&latest, "{not-json");
        assert_unknown("corrupt");
        let mut torn = hub_drain("torn");
        torn.epoch = "owner-torn".into();
        put(&latest, &serde_json::to_string(&torn).unwrap());
        assert_unknown("torn");
        std::fs::remove_file(&latest).unwrap();
        let outside = root.join("outside.json");
        put(&outside, &serde_json::to_string(&hub_drain("p1")).unwrap());
        std::os::unix::fs::symlink(&outside, &latest).unwrap();
        assert_unknown("symlink");
        std::fs::remove_file(&latest).unwrap();
        // A good receipt with this boot unreadable is UNKNOWN, not PASS.
        fleetdrain::write_manifest(&global, &hub_drain("p9"), true).unwrap();
        std::fs::remove_file(proc_root.join("sys/kernel/random/boot_id")).unwrap();
        assert_unknown("boot unread");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        // The boot before this one not on record (only this boot's own receipt): UNKNOWN, never PASS.
        std::fs::remove_file(global.join(format!(".state/boot-ready/{PREV_BOOT}.json"))).unwrap();
        std::fs::remove_file(global.join(format!(".state/boot-ready/{OLD_BOOT}.json"))).unwrap();
        assert_unknown("previous boot unrecorded");
        // A corrupt boot-ready receipt: UNKNOWN, so an older boot is never taken for the last one.
        put(&global.join(format!(".state/boot-ready/{PREV_BOOT}.json")), "{torn");
        assert_unknown("boot history corrupt");
    }

    #[test]
    fn gate10_seat_culture_red_fails_yellow_passes_and_bare_or_none_is_unknown() {
        let seat = |name: &str, state: &str, color: &str| {
            json!({"seat": name, "state": state, "family": "codex", "traits": {"hooks": {"color": color, "detail": "no settings.json"}}})
        };
        let read = |records: Vec<Value>| {
            let facts = Map::from_iter([("records".to_owned(), Value::Array(records))]);
            super::culture_reading(Some(&PageData { state: "ok".into(), sources: Vec::new(), facts }))
        };
        let r = read(vec![seat("fleet-alpha", "Listening", "red"), seat("old-seat", "Retired", "red"), seat("fleet-rest", "Paused", "red")]);
        let v = r["value"].as_str().unwrap();
        assert!(r["ok"] == json!(false) && v.contains("1 live seats of 3: 1 with a red badge") && v.contains("fleet-alpha"), "{r}");
        let r = read(vec![seat("fleet-beta", "Working", "yellow")]);
        assert!(r["ok"] == json!(true) && r["value"].as_str().unwrap().contains("YELLOW: fleet-beta"), "{r}");
        let r = read(vec![json!({"seat": "fleet-bare", "state": "Listening"})]);
        assert!(r["ok"].is_null() && r["why"].as_str().unwrap().contains("fleet-bare"), "{r}");
        assert!(read(vec![seat("old-seat", "Retired", "green")])["ok"].is_null());
        assert!(super::culture_reading(None)["ok"].is_null());
    }

    fn plant_proc_boot(proc_root: &Path, boot_id: &str, btime: u64) {
        put(&proc_root.join("sys/kernel/random/boot_id"), &format!("{boot_id}\n"));
        put(&proc_root.join("stat"), &format!("cpu 0 0 0 0\nbtime {btime}\nprocesses 42\n"));
    }

    fn boot_ready_doc(version: u64, boot_id: &str, btime: u64, uptime_s: f64, (crypttab_absent, linger_enabled, hands_free, ok): (bool, bool, bool, bool)) -> String {
        json!({"schema_version": version, "boot_id": boot_id, "btime": btime, "uptime_s": uptime_s,
            "crypttab_absent": crypttab_absent, "linger_enabled": linger_enabled, "hands_free": hands_free, "ok": ok})
        .to_string()
    }

    // danger: release: a bad or old boot receipt must never read as passed.
    #[test]
    fn gate10_boot_ready_passes_only_a_hands_free_receipt_of_this_boot() {
        let root = tmp("boot-ready");
        let (global, proc_root) = (root.join("global"), root.join("proc"));
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        let latest = global.join(".state/boot-ready/latest.json");
        let read = || super::boot_reading(&global, &proc_root);
        assert!(read()["ok"] == json!(false) && read()["value"].as_str().unwrap().starts_with("never run"), "{}", read());
        let good = boot_ready_doc(1, CUR_BOOT, CUR_BTIME, 15.4, (true, true, true, true));
        put(&latest, &good);
        assert!(read()["ok"] == json!(true) && read()["value"].as_str().unwrap().contains("15.4s"), "{}", read());
        for (doc, says) in [
            (boot_ready_doc(1, OLD_BOOT, CUR_BTIME, 12.5, (true, true, true, true)), "STALE"),
            (boot_ready_doc(1, CUR_BOOT, CUR_BTIME - 60, 12.5, (true, true, true, true)), "STALE"),
            (boot_ready_doc(1, CUR_BOOT, CUR_BTIME, 12.5, (false, true, false, false)), "not hands-free"),
        ] {
            put(&latest, &doc);
            let r = read();
            assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains(says), "{says}: {r}");
        }
        for doc in [&good[..good.len() - 9], "[1]", "{}", &boot_ready_doc(2, CUR_BOOT, CUR_BTIME, 12.5, (true, true, true, true))] {
            put(&latest, doc);
            assert!(read()["ok"].is_null() && read()["value"].is_null(), "{doc}: {}", read());
        }
        let outside = root.join("outside.json");
        put(&outside, &good);
        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink(&outside, &latest).unwrap();
        assert!(read()["ok"].is_null() && read()["value"].is_null(), "{}", read());
    }

    /// danger: reached-people: uncached release-vm-boot reads re-read every receipt on every /health draw
    #[test]
    fn vm_boot_warm_read_serves_settled_receipts_from_cache_and_refuses_symlinks() {
        let root = tmp("vm-boot-cached");
        let global = root.join("global");
        let dir = global.join(".state/release-vm-boot");
        let live_sha = format!("{:040x}", 31);
        for i in 0..32u32 {
            let mut doc = vm_receipt(&format!("{i:040x}"), 0.0, true);
            doc["at"] = json!(1_700_000_000.0 + f64::from(i));
            doc["pad"] = json!("x".repeat(2048));
            vm_file(&global, &doc);
        }
        let settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let under = |_: &str, _: &str| Ok(true);
        let first = super::read_vm_boot(&global, Some(&live_sha), 6.0, 1_700_000_100.0, &under);
        assert_eq!(first["ok"], json!(true), "{first}");

        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let second = super::read_vm_boot(&global, Some(&live_sha), 6.0, 1_700_000_100.0, &under);
            let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert_eq!(second["ok"], json!(true), "{second}");
            assert!(d < 8192, "warm read_vm_boot must serve settled receipts from cache (rchar={d})");
        }

        drop(settled);
        // Symlinked receipt for the live release must still fail closed (UNKNOWN).
        let live_path = dir.join(format!("{live_sha}.json"));
        let outside = root.join("outside.json");
        std::fs::rename(&live_path, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &live_path).unwrap();
        let sym = super::read_vm_boot(&global, Some(&live_sha), 6.0, 1_700_000_100.0, &under);
        assert!(sym["ok"].is_null(), "symlinked vm-boot receipt must fail closed: {sym}");
    }
}
