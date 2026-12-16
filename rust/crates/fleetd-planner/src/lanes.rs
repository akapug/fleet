//! `fleet capacity lanes [--json]` (gen3 fleetd/capboard.py `_lanes`, fleetd/capacity.py `pace_text`, `hub_text`,
//! `room_text`): the one consolidated capacity-and-pace line.
//!
//! THE LINE IS THE SAME THREE CLAUSES gen3 prints, each over a reader this crate already holds:
//!   pace  `capacity.pace_text` over the pools `Room::load` read (one `rooms::pool_text` per shown room, plus the count
//!         of detail pools that did not read), never a number over a record that did not read. The board's key-spend
//!         allowance rooms are NOT in this clause: that reader refreshes the key-spend record (`meters::keyspend_allowance_rooms`
//!         -> `keyspend::refresh_if_sources`), a write a read verb must not make; the board, which owns that refresh, shows them;
//!   hub   `capacity.hub_text` over `_hub`'s shape, ported here: `/proc/loadavg` for load1, the core count, the pressure
//!         cores arm's record (`.state/pressure-watch-cores.json`, the 5 s /proc/stat busy share, fresh within gen3
//!         pressure.MAX_GAP_S 180 s) for the real idle share, `/proc/pressure/cpu` for the CPU pressure, and each core's
//!         cpufreq ceiling for the clock note. Load average is run-queue depth and is said as load, never as idle
//!         (11-12: load1 20.9 on 24 cores read "13% idle" while vmstat said 72-78% idle). Every part that cannot read is
//!         UNKNOWN naming why, never a guess;
//!   room  `capacity.room_text` over the seats the fresh free-slots memos prove have room (`reading::shared_read`).
//!
//! THE LANE PLAN'S MEMO IS RETIRED (meta 12-15 RETIRE, not port): gen3's only writer was queue_pull's lane-plan tick,
//! removed with the task-generating controllers, and the gen5 pass records modes edges only, so `.state/lane-plan.json`
//! and `lane-forecast.jsonl` have had no writer since 12-06. Reading them here showed a dead file as a live plan; the
//! readers are gone with the file's last reader, and the pass's own record is the modes ledger.

use crate::board;
use crate::capacity::Inputs;
use crate::reading::{self, Room};
use crate::rooms;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Value};
use std::path::Path;

/// gen3 pressure.MAX_GAP_S: past three minutes between two samples nothing proves a run held.
const MAX_GAP_S: f64 = 180.0;
/// The kernel's online CPU list, the file sysconf(_SC_NPROCESSORS_ONLN) reads.
const ONLINE_CPUS: &str = "/sys/devices/system/cpu/online";

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    // gen3 `_lanes` accepts --json and --table (the table is the human form, so --table is the default one).
    let flags = match crate::capverbs::guard("lanes", rest, &["--json", "--table"], &[]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let json_out = flags.contains_key("--json");
    let inputs = Inputs::load(call.state_root, call.now);
    if inputs.settings.is_err() {
        let why = inputs.settings.as_ref().err().map(ToString::to_string).unwrap_or_default();
        return crate::capverbs::refuse(
            1,
            "settings_unread",
            format!("fleet capacity lanes: UNKNOWN: settings unread ({why}); nothing read"),
            json_out,
        );
    }
    let room = Room::load(call.state_root, &inputs.settings, call.now);
    let hub = hub(call.state_root, call.now);
    if json_out {
        // gen3: `json.dumps(dict(reading, ...))`: the capacity reading gen3's `capacity.read()` answers. The lane plan's
        // three keys are gone with the memo they read (see the module note).
        let census = json!({"live": null, "why": "no hook call to count from", "parts": {}});
        let mut doc = reading::read(&inputs, &room, call.state_root, "", &census, call.now);
        // gen3 reads with no seat (`capacity.read(seat=None)`): the document's seat is null, not an empty name.
        doc["seat"] = Value::Null;
        doc["hub"] = hub;
        return CliAnswer::out(0, vec![
            String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default()).into(),
        ]);
    }
    let (pace, pools_why) = pace_text(&room);
    CliAnswer::out(0, vec![format!(
        "lanes (consolidated into the capacity line): {}; {}; {}",
        if let Some(why) = pools_why { format!("no credential reading ({why}), so no lane number; refresh usage in the pane host on the live account home; fleet creds shows the next resident reading") } else { pace },
        hub_text(&hub),
        room_text(&reading::shared_read(&inputs, &room, call.state_root, call.now)),
    )])
}

/// gen3 `capacity.pace_text`: each shown pool's own text, the count of detail pools that did not read, or the reason no
/// pool read at all.
fn pace_text(room: &Room) -> (String, Option<String>) {
    let pools = match &room.pools {
        Ok(p) => p,
        Err(why) => return (String::new(), Some(why.clone())),
    };
    let mut parts: Vec<String> = pools.iter().filter(|p| board::shown(p)).map(|p| rooms::pool_text(&p.room)).collect();
    let unread = pools.len() - parts.len();
    if unread > 0 {
        parts.push(format!("{unread} detail pool{} unread", if unread == 1 { "" } else { "s" }));
    }
    (parts.join("; "), None)
}

/// gen3 `capacity.room_text`: the seats the fresh memos prove have room, or UNKNOWN naming why none was read.
fn room_text(shared: &Value) -> String {
    let room = &shared["seats_room"];
    match room["count"].as_i64() {
        Some(n) => format!("{n} seat{} with room", if n == 1 { "" } else { "s" }),
        None => format!("seats with room UNKNOWN ({})", room["why"].as_str().unwrap_or("no reason given")),
    }
}

/// gen3 `capacity.hub_text`: the hub's real idle share, its CPU pressure and its load as load, a capped clock beside them.
fn hub_text(hub: &Value) -> String {
    let num = |v: &Value| v.as_f64();
    let load = match (num(&hub["load1"]), num(&hub["cores"])) {
        (Some(load1), Some(cores)) if cores >= 1.0 => {
            format!(", load1 {load1:.1} / {} cores (run queue, not idle)", cores as i64)
        }
        _ => String::new(),
    };
    let psi = num(&hub["psi_cpu"]).map_or_else(String::new, |p| format!(", cpu pressure avg60 {p:.1}%"));
    let text = match num(&hub["idle_pct"]) {
        None => format!("hub idle UNKNOWN ({}){psi}{load}", hub["why"].as_str().unwrap_or("no reason given")),
        Some(idle) => {
            // gen3 `" over %ds" if hub.get("idle_window_s")`: a zero window says nothing.
            let window = num(&hub["idle_window_s"]).filter(|w| *w != 0.0).map_or_else(String::new, |w| format!(" over {}s", w as i64));
            // gen3 `round` is Python's: halves to even (12.5 -> 12), as rooms.rs pct does.
            format!("hub {}% idle (/proc/stat{window}){psi}{load}", idle.round_ties_even() as i64)
        }
    };
    match clock_text(&hub["clock"]) {
        Some(clock) => format!("{text}; {clock}"),
        None => text,
    }
}

/// gen3 `capacity.clock_text`: the capped-clock note, or None when no core is held under its part's peak.
fn clock_text(clock: &Value) -> Option<String> {
    let capped = clock["capped"].as_i64().unwrap_or(0);
    if capped <= 0 {
        return None;
    }
    let num = |k: &str| clock[k].as_f64().unwrap_or(0.0);
    let (max, hw, cores) = (num("max_ghz"), num("hw_ghz"), clock["cores"].as_i64().unwrap_or(0));
    let mut extra: Vec<String> = Vec::new();
    if let Some(profile) = clock["profile"].as_str().filter(|p| !p.is_empty()) {
        extra.push(format!("profile {profile}"));
    }
    if clock["boost"] == false {
        extra.push("boost off".into());
    }
    Some(format!(
        "cpu clock CAPPED {max:.2} of {hw:.2} GHz on {capped}/{cores} cores{} (single-thread latency reads ~{slower:.1}x slower)",
        if extra.is_empty() { String::new() } else { format!(" ({})", extra.join(", ")) },
        slower = if max > 0.0 { hw / max } else { 0.0 },
    ))
}

/// gen3 `capacity._hub`, ported to the files it reads outside the kernel: `/proc/loadavg` (load1), the core count, the
/// pressure cores arm's record for the real idle share, `/proc/pressure/cpu` for the CPU pressure and each core's
/// cpufreq ceiling for the clock note. A part that cannot read is None with its why, never a guess, and the whole reading
/// never runs a process.
fn hub(state_root: &Path, now: f64) -> Value {
    // gen3 `os.sysconf("SC_NPROCESSORS_ONLN")`: the CPUs the kernel has online, not this process's affinity or cgroup
    // quota (`available_parallelism` read 32 under CPUQuota=3200% on a 48-thread node).
    // fail-open-allow: kernel pseudo-file (/proc or /sys), sampled each read, not a record fleet owns; an unreadable one reads as absent (null) in the sample; 0 becomes null cores just below
    let cores = std::fs::read_to_string(ONLINE_CPUS).ok().and_then(|t| online_cpus(&t)).unwrap_or(0);
    let mut why: Option<String> = None;
    // fail-open-allow: kernel pseudo-file (/proc or /sys), sampled each read, not a record fleet owns; an unreadable one reads as absent (null) in the sample; this one also names itself in the sample's why
    let load1 = match std::fs::read_to_string("/proc/loadavg") {
        Ok(text) => text.split_whitespace().next().and_then(|w| w.parse::<f64>().ok()),
        Err(_) => {
            why = Some("loadavg unreadable: OSError".into());
            None
        }
    };
    let cores = if cores >= 1 {
        Some(cores)
    } else {
        why = Some(why.unwrap_or_else(|| "core count unreadable".into()));
        None
    };
    let mut idle_pct = None;
    let mut idle_window_s = None;
    if let Some(doc) = cores_record(state_root) {
        let (pct, at) = (doc["pct"].as_f64(), doc["pct_at"].as_f64());
        if let (Some(pct), Some(at)) = (pct, at) {
            if 0.0 <= now - at && now - at <= MAX_GAP_S {
                idle_pct = Some(round1(100.0 - pct));
                idle_window_s = doc["pct_window"].as_f64();
            }
        }
    }
    // gen3 `_hub` (capacity.py:2784-2789): a fresh sample clears the why; else gen3's own words, true here too (gen5
    // holds no stack hub reading in the verb's process).
    if idle_pct.is_some() {
        why = None;
    } else {
        why = Some(why.unwrap_or_else(|| {
            "no fresh /proc/stat sample (no stack reading in this process, the cores arm's record stale or absent)".into()
        }));
    }
    // fail-open-allow: kernel pseudo-file (/proc or /sys), sampled each read, not a record fleet owns; an unreadable one reads as absent (null) in the sample
    let psi_cpu = std::fs::read_to_string("/proc/pressure/cpu").ok().and_then(|text| psi(&text));
    json!({"load1": load1, "cores": cores, "idle_pct": idle_pct, "idle_window_s": idle_window_s,
           "psi_cpu": psi_cpu, "clock": cpu_clock(Path::new("/sys")), "source": null, "why": why})
}

/// The pressure cores arm's record (`fleetd/bones/pressure.py` CORES_STATE): the 5 s busy share of the hub's CPUs.
fn cores_record(state_root: &Path) -> Option<Value> {
    let path = state_root.join(".state").join("pressure-watch-cores.json");
    // fail-open-allow: gen3 pk.read_json answers None for an absent, unreadable or malformed record: no sample, no idle
    let bytes = std::fs::read(&path).ok()?;
    match fleetd_infra::json::decode::<Value>(&bytes).ok()? {
        Value::Object(doc) => Some(Value::Object(doc)),
        _ => None,
    }
}

/// gen3 `stack._psi`: the `some` line's `avg60`, in percent.
fn psi(text: &str) -> Option<f64> {
    text.lines().find(|l| l.starts_with("some ")).and_then(|l| {
        l.split_whitespace().find_map(|w| w.strip_prefix("avg60=")).and_then(|v| v.parse().ok())
    })
}

/// gen3 `stack.cpu_clock`: each core's clock ceiling against the most the part can run, and the platform profile when the
/// firmware names one. A capped clock makes every single-thread latency reading slower by the ratio, so it is said beside
/// them. A few tiny sysfs reads per core; no process.
fn cpu_clock(sys_root: &Path) -> Value {
    let base = sys_root.join("devices").join("system").join("cpu");
    let Ok(entries) = std::fs::read_dir(&base) else { return Value::Null };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("cpu") && n[3..].chars().all(|c| c.is_ascii_digit()))
        .collect();
    names.sort();
    let (mut cores, mut capped, mut ceil, mut peak) = (0_i64, 0_i64, Vec::new(), Vec::new());
    for name in names {
        let freq = base.join(&name).join("cpufreq");
        let limit = khz(&freq.join("scaling_max_freq"));
        let top = [khz(&freq.join("cpuinfo_max_freq")), khz(&freq.join("amd_pstate_max_freq"))]
            .into_iter()
            .flatten()
            .fold(None::<f64>, |held, v| Some(held.map_or(v, |h| h.max(v))));
        let (Some(limit), Some(top)) = (limit, top) else { continue };
        if limit <= 0.0 || top <= 0.0 {
            continue;
        }
        cores += 1;
        ceil.push(limit);
        peak.push(top);
        if limit < top * 0.98 {
            capped += 1;
        }
    }
    if cores == 0 {
        return Value::Null;
    }
    // fail-open-allow: kernel pseudo-file (/proc or /sys), sampled each read, not a record fleet owns; an unreadable one reads as absent (null) in the sample
    let profile = std::fs::read_to_string(sys_root.join("firmware").join("acpi").join("platform_profile"))
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|p| !p.is_empty());
    let boost = khz(&base.join("cpu0").join("cpufreq").join("boost")).map(|v| v != 0.0);
    let min_ceil = ceil.iter().copied().fold(f64::INFINITY, f64::min);
    let max_peak = peak.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    json!({"cores": cores, "capped": capped, "max_ghz": round2(min_ceil / 1e6), "hw_ghz": round2(max_peak / 1e6),
           "profile": profile, "boost": boost})
}

/// gen3 `stack._khz`: one frequency file's number (kHz).
fn khz(path: &Path) -> Option<f64> {
    // fail-open-allow: kernel pseudo-file (/proc or /sys), sampled each read, not a record fleet owns; an unreadable one reads as absent (null) in the sample
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// The count of the kernel's online CPU list (`0-47`, `0-3,8-11`, `5`); None when it does not parse.
fn online_cpus(list: &str) -> Option<i64> {
    let mut n = 0_i64;
    for part in list.trim().split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b) = (a.trim().parse::<i64>().ok()?, b.trim().parse::<i64>().ok()?);
        if b < a {
            return None;
        }
        n += b - a + 1;
    }
    (n >= 1).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::{hub_text, online_cpus};
    use serde_json::json;

    #[test]
    fn idle_rounds_halves_to_even_as_gen3_round_does() {
        let text = hub_text(&json!({"idle_pct": 12.5, "load1": null, "cores": null}));
        assert!(text.starts_with("hub 12% idle"), "{text}");
        let text = hub_text(&json!({"idle_pct": 13.5, "load1": null, "cores": null}));
        assert!(text.starts_with("hub 14% idle"), "{text}");
    }

    #[test]
    fn cores_are_the_online_list_count() {
        assert_eq!(online_cpus("0-47\n"), Some(48));
        assert_eq!(online_cpus("0-3,8-11"), Some(8));
        assert_eq!(online_cpus("5"), Some(1));
        assert_eq!(online_cpus(""), None);
        assert_eq!(online_cpus("3-1"), None);
    }
}
