//! The job registry: every scheduled job gen3 runs, one registration per row of this duty's ledger (`ledger/duty5.jsonl`,
//! class `timer`), compiled in so the clock and the ledger cannot disagree. Each row names the duty that owns its body
//! (`producer_duty`). A body is mounted by its owner (`Bones::mount`); one not mounted yet answers `not_implemented`
//! naming that duty whenever it is asked to run, and `fleet jobs` lists it as such: never a silent skip. A row the owner
//! dropped (status `drop`) stays registered, so the clock still names the job gen3 ran, and answers `dropped` with its
//! divergence and the owner's words; it takes no body. A mapped job whose divergence names a job service is served there.
//! A row gen3 itself retired (status `delete`, the ledger's retired status) is no job: it is not registered, so the clock
//! neither lists it nor answers "not built" for it (`timer:kernel:tick:pressure-stall`, gen3 c51563298d).

use crate::clock::Outcome;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The ledger rows, as committed.
pub const LEDGER: &str = include_str!("../../../../ledger/duty5.jsonl");

/// One scheduled job gen3 runs (`kind`: systemd-timer, kernel-tick, kernel-subscription, ...; `clock`: `look` for the
/// look clock else the one clock; `status`: `drop` or `mapped`; `divergence`: ledger/divergences.jsonl id; `owner_ack`:
/// verbatim DECISIONS words).
#[derive(Clone, Debug, Deserialize)]
pub struct Registration {
    pub id: String, pub kind: String,
    #[serde(default)] pub producer_duty: Value,
    #[serde(default)] pub unit: Option<String>,
    #[serde(default)] pub schedule_setting: Option<String>,
    #[serde(default)] pub schedule_default: Option<String>,
    #[serde(default)] pub interval_setting: Option<String>,
    #[serde(default)] pub gen3_source: Option<String>,
    #[serde(default)] pub clock: Option<String>,
    #[serde(default)] pub status: Option<String>,
    #[serde(default)] pub divergence: Option<String>,
    #[serde(default)] pub owner_ack: Option<OwnerAck>,
}

/// The owner's answer a drop carries: his words, typos kept, and when he said them (PT).
#[derive(Clone, Debug, Deserialize)]
pub struct OwnerAck { pub words: String, pub at: String }

impl Registration {
    /// The duty whose body this is; None for a row the map left unowned.
    pub fn duty(&self) -> Option<u8> { self.producer_duty.as_u64().and_then(|d| u8::try_from(d).ok()) }
    /// The name a reader knows the job by: the id without its `timer:` class prefix.
    pub fn name(&self) -> &str { self.id.strip_prefix("timer:").unwrap_or(&self.id) }
    pub fn is_unit_timer(&self) -> bool { self.kind == "systemd-timer" }
    /// Whether this job runs on the look clock.
    pub fn looks(&self) -> bool { self.clock.as_deref() == Some("look") }

    /// What a job the owner dropped answers in place of a run: its divergence and his words. None for any other row.
    pub fn dropped(&self) -> Option<String> {
        if self.status.as_deref() != Some("drop") { return None; }
        let div = self.divergence.as_deref().unwrap_or("?");
        let ack = self.owner_ack.as_ref().map_or_else(String::new, |a| format!(", owner {}: \"{}\"", a.at, a.words));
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
        let acked = reg.owner_ack.as_ref().is_some_and(|a| named(Some(&a.words)) && named(Some(&a.at)));
        if reg.status.as_deref() == Some("drop") && !(named(reg.divergence.as_deref()) && acked) {
            return Err(format!("ledger line {}: a dropped job names its divergence and the owner's owner_ack {{words, at}}", n + 1));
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

    #[test]
    fn every_scheduled_job_of_the_map_is_registered_once_with_its_owner() {
        let regs = registrations().unwrap();
        assert_eq!(
            regs.len(),
            208,
            "docs/duty5-bones.md: the clock's 208 scheduled jobs (pressure-stall retired with gen3 c51563298d; main-steps added by task/13713; the seat-harness stale-binary tick added by the 12-12 seat-stale-binary-1212 lane; desktop-wake probe added for gate 1; the owner-push-retry pass added by the 12-14 duty-8 reach lane)"
        );
        assert!(!regs.iter().any(|r| r.id == "timer:kernel:tick:pressure-stall"), "a gen3-retired row is no job");
        let mut ids: Vec<&str> = regs.iter().map(|r| r.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 208, "one registration per job");
        assert!(ids.contains(&"timer:kernel:tick:stalled-lanes"));
        assert!(ids.contains(&"timer:kernel:tick:desktop-wake"));
        assert_eq!(regs.iter().filter(|r| r.is_unit_timer()).count(), 25);
        let owned = regs.iter().filter(|r| r.duty().is_some()).count();
        assert_eq!(owned, 208, "each body names its duty");
        let others = regs
            .iter()
            .filter(|r| r.duty().is_some_and(|d| d != 5))
            .count();
        assert!(others >= 150, "most bodies are other duties': {others}");
        let dropped: Vec<&str> = regs.iter().filter(|r| r.dropped().is_some()).map(|r| r.id.as_str()).collect();
        assert_eq!(dropped, ["timer:pass:autofold", "timer:pass:sidecar-fold"], "the owner's drops (divergence drop-autofold)");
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
    }
}
