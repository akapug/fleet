
use crate::clock::Outcome;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The ledger rows, as committed.
pub const LEDGER: &str = include_str!("../../../../ledger/duty5.jsonl");

#[derive(Clone, Debug, Deserialize)]
pub struct Registration {
    pub id: String, pub kind: String,
    #[serde(default)] pub producer_duty: Value,
    #[serde(default)] pub unit: Option<String>,
    #[serde(default)] pub schedule_setting: Option<String>,
    #[serde(default)] pub schedule_default: Option<String>,
    #[serde(default)] pub interval_setting: Option<String>,
    #[serde(default)] pub prior_source: Option<String>,
    #[serde(default)] pub clock: Option<String>,
    #[serde(default)] pub status: Option<String>,
    #[serde(default)] pub divergence: Option<String>,
    #[serde(default)] pub owner_ack: Option<OwnerAck>,
}

/// The owner's answer a drop carries: when he said it (PT), and his words, typos kept, or in the public tree, which holds
/// no words of his, the name of the record that does.
#[derive(Clone, Debug, Deserialize)]
pub struct OwnerAck { pub at: String, #[serde(default)] pub words: Option<String>, #[serde(default)] pub record: Option<String> }

impl Registration {
    /// The duty whose body this is; None for a row the map left unowned.
    pub fn duty(&self) -> Option<u8> { self.producer_duty.as_u64().and_then(|d| u8::try_from(d).ok()) }
    /// The name a reader knows the job by: the id without its `timer:` class prefix.
    pub fn name(&self) -> &str { self.id.strip_prefix("timer:").unwrap_or(&self.id) }
    pub fn is_unit_timer(&self) -> bool { self.kind == "systemd-timer" }
    /// Whether this job runs on the look clock.
    pub fn looks(&self) -> bool { self.clock.as_deref() == Some("look") }
    /// Whether this job runs on an off-clock worker thread (`"clock": "worker"`).
    pub fn offloads(&self) -> bool { self.clock.as_deref() == Some("worker") }

    /// What a job the owner dropped answers in place of a run: its divergence and his words. None for any other row.
    pub fn dropped(&self) -> Option<String> {
        if self.status.as_deref() != Some("drop") { return None; }
        let div = self.divergence.as_deref().unwrap_or("?");
        let ack = self.owner_ack.as_ref().map_or_else(String::new, |a| match &a.words {
            Some(words) => format!(", owner {}: \"{words}\"", a.at),
            None => format!(", owner {}", a.at),
        });
        Some(format!("divergence {div}{ack}"))
    }

    pub(crate) fn no_body(&self, services: &BTreeMap<String, String>) -> Option<Outcome> {
        if let Some(why) = self.dropped() { return Some(Outcome::Dropped(why)); }
        if self.status.as_deref() != Some("mapped") { return None; }
        services.get(self.divergence.as_ref()?).cloned().map(Outcome::ServedElsewhere)
    }
}

/// Read the compiled divergence ledger at clock startup, not when someone runs `fleet jobs`.
pub(crate) fn job_services() -> Result<BTreeMap<String, String>, String> {
    #[derive(Deserialize)]
    struct Divergence { id: String, job_service: Option<String> }
    let mut services = BTreeMap::new();
    for (n, line) in include_str!("../../../../ledger/divergences.jsonl").lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let row: Divergence = fleetd_infra::json::decode(line.as_bytes()).map_err(|e| format!("divergences line {}: {e}", n + 1))?;
        if let Some(service) = row.job_service {
            if service.trim().is_empty() || services.insert(row.id, service).is_some() {
                return Err(format!("divergences line {}: empty or duplicate job service", n + 1));
            }
        }
    }
    Ok(services)
}

#[derive(Deserialize)]
struct Row { class: String, #[serde(default)] status: Option<String> }

/// Every timer row of the ledger, in ledger order. A row that does not read is an error naming its line.
pub fn registrations() -> Result<Vec<Registration>, String> {
    let mut out = Vec::new();
    for (n, line) in LEDGER.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let row: Row = fleetd_infra::json::decode(line.as_bytes()).map_err(|e| format!("ledger line {}: {e}", n + 1))?;
        if row.class != "timer" || row.status.as_deref() == Some("delete") { continue; }
        let reg: Registration = fleetd_infra::json::decode(line.as_bytes()).map_err(|e| format!("ledger line {}: {e}", n + 1))?;
        let named = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
        let acked = reg.owner_ack.as_ref().is_some_and(|a| named(a.words.as_deref().or(a.record.as_deref())) && named(Some(&a.at)));
        if reg.status.as_deref() == Some("drop") && !(named(reg.divergence.as_deref()) && acked) {
            return Err(format!("ledger line {}: a dropped job names its divergence and the owner's owner_ack {{words or record, at}}", n + 1));
        }
        out.push(reg);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_needs_mapped_status_and_a_known_service_to_be_served_elsewhere() {
        let services = job_services().unwrap();
        let mut job = registrations().unwrap().into_iter().find(|r| r.name() == "pass:capacity-board").unwrap();
        assert!(matches!(job.no_body(&services), Some(Outcome::ServedElsewhere(_))));
        job.status = Some("tested".into());
        assert_eq!(job.no_body(&services), None);
        job.status = Some("mapped".into());
        job.divergence = Some("unknown-divergence".into());
        assert_eq!(job.no_body(&services), None);
        job.divergence = Some("drop-autofold".into());
        assert_eq!(job.no_body(&services), None);
    }

    /// The live timer rows of the ledger, counted apart from `registrations`: the ledger is the count, so no test, doc
    /// or comment keeps one by hand.
    fn live_timer_rows() -> usize {
        LEDGER
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["class"] == "timer" && v["status"] != "delete")
            .count()
    }

    #[test]
    fn every_scheduled_job_of_the_map_is_registered_once_with_its_owner() {
        let regs = registrations().unwrap();
        let rows = live_timer_rows();
        assert!(rows >= 150, "the ledger holds the clock's scheduled jobs: {rows}");
        assert_eq!(regs.len(), rows, "one registration per timer row of ledger/duty5.jsonl not retired");
        assert!(!regs.iter().any(|r| r.id == "timer:kernel:tick:pressure-stall"), "a retired row is no job");
        let mut ids: Vec<&str> = regs.iter().map(|r| r.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), rows, "one registration per job");
        assert!(!ids.contains(&"timer:kernel:tick:stalled-lanes"), "a retired row is no job");
        assert!(!ids.contains(&"timer:kernel:tick:helper-pool"), "a retired row is no job");
        assert!(!ids.contains(&"timer:kernel:tick:auto-queue"), "a quiet lane is not permission to submit it");
        assert!(ids.contains(&"timer:kernel:tick:desktop-wake"));
        let owned = regs.iter().filter(|r| r.duty().is_some()).count();
        assert_eq!(owned, rows, "each body names its duty");
        let others = regs
            .iter()
            .filter(|r| r.duty().is_some_and(|d| d != 5))
            .count();
        assert!(others > rows / 2, "most bodies are other duties': {others} of {rows}");
        let dropped: Vec<&str> = regs.iter().filter(|r| r.dropped().is_some()).map(|r| r.id.as_str()).collect();
        assert_eq!(dropped, ["timer:pass:autofold", "timer:pass:sidecar-fold"], "the owner's drops (divergence drop-autofold)");
    }

    #[test]
    fn the_map_keeps_no_hand_count_of_the_clocks_jobs() {
        // docs/duty5-bones.md is the private map (the public copy ships the ledger, not the map): absent, nothing to judge.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../docs/duty5-bones.md");
        let Ok(map) = std::fs::read_to_string(path) else { return };
        let num = |s: &str| {
            let s = s.trim_start_matches('(').trim_end_matches(&[')', ',', ';'][..]);
            !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
        };
        let mut pinned = Vec::new();
        for line in map.lines() {
            let mut t: Vec<&str> = line.split_whitespace().collect();
            t.extend(["", ""]);
            for i in 0..t.len() - 2 {
                // "213 scheduled jobs", "the 212 `timer` rows", "Timers (214)", "timer 216 (213 scheduled jobs ..."
                if (num(t[i]) && t[i + 1] == "scheduled" && t[i + 2].starts_with("job"))
                    || (num(t[i]) && t[i + 1] == "`timer`")
                    || (t[i] == "Timers" && t[i + 1].starts_with('(') && num(t[i + 1]))
                    || (t[i] == "timer" && num(t[i + 1]))
                {
                    pinned.push(t[i..i + 3].join(" "));
                }
            }
        }
        assert!(
            pinned.is_empty(),
            "docs/duty5-bones.md keeps a hand count of the ledger's jobs: {pinned:?}. The ledger is the count; a count kept by \
             hand is the hunk every lane adding a job edits, so two such lanes conflict at the land"
        );
    }

    #[test]
    fn blocking_subprocess_and_network_passes_schedule_on_the_look_clock() {
        let regs = registrations().unwrap();
        for id in [
            "timer:pass:shared-ff",
            "timer:pass:agy-usage",
            "timer:pass:longtail-usage",
            "timer:pass:usage",
        ] {
            let reg = regs
                .iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("{id} must be registered in ledger/duty5.jsonl"));
            assert!(
                reg.looks(),
                "{id} runs blocking subprocess/network probes and must declare \"clock\": \"look\" so it cannot stall bones-clock"
            );
        }
        for id in [
            "timer:kernel:tick:plan-lead-tick",
            "timer:kernel:sub:lane-fill-nudge",
            "timer:kernel:tick:idle-seat",
            "timer:kernel:tick:lane-fill",
            "timer:kernel:tick:not-whole",
            "timer:kernel:tick:reserve-park",
            "timer:pass:landmeter",
            "timer:kernel:tick:wall-door",
            "timer:kernel:sub:wall-custody-handoff",
            "timer:kernel:tick:lane-capacity",
            "timer:kernel:source:trunk",
            "timer:pass:goal-rearm",
            "timer:pass:incidents",
            "timer:pass:chat-flush",
            "timer:kernel:tick:stand-in",
            "timer:pass:seat-events",
            "timer:pass:chat-positions",
        ] {
            let reg = regs
                .iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("{id} must be registered in ledger/duty5.jsonl"));
            assert!(
                reg.offloads(),
                "{id} must declare \"clock\": \"worker\" so it runs off bones-clock"
            );
        }
    }

    #[test]
    fn retired_goal_clock_jobs_are_not_registered() {
        let regs = registrations().unwrap();
        for id in [
            "timer:kernel:source:goal",
            "timer:kernel:sub:goal-stall-notices",
            "timer:kernel:sub:goal-ask-notice",
            "timer:kernel:sub:goal-main",
        ] {
            assert!(
                !regs.iter().any(|r| r.id == id),
                "retired goal clock job {id} must not be registered in ledger/duty5.jsonl"
            );
        }
        assert!(regs.iter().any(|r| r.id == "timer:kernel:sub:goal-ready-not-live"));
    }

    #[test]
    fn retired_lane_slots_jobs_are_not_registered() {
        let regs = registrations().unwrap();
        for id in ["timer:kernel:tick:lane-slots", "timer:kernel:sub:lane-slot-empty"] {
            assert!(
                !regs.iter().any(|r| r.id == id),
                "retired hollow job {id} must not be registered in ledger/duty5.jsonl"
            );
        }
    }
}
