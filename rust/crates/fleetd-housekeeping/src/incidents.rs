//! Data-driven resident incident watch (`timer:pass:incidents`, Duty 13).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fleetd_infra::fs::{read_regular, LockGuard};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::incidents_dark::{dark_covers, dark_file_path, dark_live, DarkRecord};
pub use crate::incidents_probes::{
    evaluate_paused_past_due, evaluate_timer_failed, extract_board_findings, load_pause_registry,
    parse_board_owners, probe_agent_link, probe_baseload_switch_log, BOARD_OWNERS_SETTING,
    probe_dead_lead, probe_front_socket_hello, probe_hog_tool_child, probe_hook_homes_drift,
    probe_hub_power_on_ac, probe_kernel_oom, probe_land_flow, probe_login_expiry,
    probe_quota_underburn, read_host_pressure, repair_agent_link, restart_residents_systemd,
    scan_hog_tool_children, BoardFinding, LandFlowBars, PauseRegistryLoad,
};
use crate::settings::Settings;
use crate::{atomic_write_bytes, CommandOutput};

/// Notification kind for non-storm owner alerts (digest only; intentionally NOT in `notify.phone_kinds`).
pub const OWNER_ALERT_KIND: &str = "notice";

pub const TRY_LIMIT_IN_WINDOW: usize = 2;
pub const TRY_WINDOW_S: f64 = 21_600.0;
pub const REPAIR_MIN_LOOKS: u32 = 2;
pub const REPAIR_MIN_SPAN_S: f64 = 60.0;
pub const UNIT_START_HOLD_S: f64 = 300.0;
pub const AGENT_LINK_ANTIFIGHT_S: f64 = 86_400.0;
pub const PRESSURE_FULL_AVG10_BAR: f64 = 10.0;

/// Legacy incident rows retired because their services/runners no longer exist.
pub const RETIRED_INCIDENTS: &[(&str, &str)] = &[
    (
        "chat-node-memory",
        "fleet-chat-node.service retired; in-process chat memory is covered by resident-vitals",
    ),
    (
        "runner-drift",
        "legacy fabric runner/bin + deploy-runner.sh retired; native release follow owns drift",
    ),
];

const FRONT_UNITS: &[&str] = &[crate::incidents_probes::FRONT_SYSTEMD_UNIT];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Green,
    Red,
    Unknown,
    Planned,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Green => "GREEN",
            Status::Red => "RED",
            Status::Unknown => "UNKNOWN",
            Status::Planned => "PLANNED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RepairTier {
    Tier1LinksAndFiles = 1,
    Tier2InProcessListener = 2,
    Tier3Restart = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlertOwner {
    Owner,
    FleetLead,
    FabLead,
    OwnerAndFleetLead,
}

#[derive(Debug, Clone, Copy)]
pub struct IncidentSpec {
    pub id: &'static str,
    pub summary: &'static str,
    pub repair_tier: Option<RepairTier>,
    pub fallback_tier: Option<RepairTier>,
    pub owner: AlertOwner,
    pub units: &'static [&'static str],
    pub self_probe: bool,
    pub every_s: Option<f64>,
}

/// The 21 live incident specifications (5 bounded auto-repairs + 16 probe+row/page sensors).
pub const ENTRIES: &[IncidentSpec] = &[
    // --- 5 bounded auto-repairs ---
    IncidentSpec {
        id: "seat-skills-link",
        summary: "seat skills symlink matches canonical skills hub (create-only repair)",
        repair_tier: Some(RepairTier::Tier1LinksAndFiles),
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "agent-link-stomped",
        summary: "local agent symlink points to grok agent binary (atomic repoint, 24h anti-fight)",
        repair_tier: Some(RepairTier::Tier1LinksAndFiles),
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "early-hooks",
        summary: "hook homes carry no stale legacy hook commands (hook-homes-drift sync repair)",
        repair_tier: Some(RepairTier::Tier1LinksAndFiles),
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "console-tailnet-down",
        summary: "console tailnet phone door responds (Tier 2 in-process rebind, Tier 3 restart fallback)",
        repair_tier: Some(RepairTier::Tier2InProcessListener),
        fallback_tier: Some(RepairTier::Tier3Restart),
        owner: AlertOwner::Owner,
        units: FRONT_UNITS,
        self_probe: true,
        every_s: None,
    },
    IncidentSpec {
        id: "web-chat-down",
        summary: "console loopback /health responds (guarded restart-residents fallback)",
        repair_tier: Some(RepairTier::Tier3Restart),
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: FRONT_UNITS,
        self_probe: true,
        every_s: None,
    },
    // --- 16 probe + bounded latched row/page sensors ---
    IncidentSpec {
        id: "resident-vitals",
        summary: "resident memory growth and hook latency baseline (stack_pass)",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: FRONT_UNITS,
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "trunk-keeper-overdue",
        summary: "trunk keeper verdict freshness",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FabLead,
        units: &["fab-ci-trunk.timer", "fab-ci-trunk.service"],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "early-units",
        summary: "no retired/dropped legacy units running (report-only)",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "quota-underburn",
        summary: "prepaid quota headroom projected at reset inside lead window",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "chat-signing-gap",
        summary: "chat rooms free of BAD-SIG and non-exempt UNSIGNED rows",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::OwnerAndFleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "timer-failed",
        summary: "rendered user timers and backing services active or paused/dark",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::OwnerAndFleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "paused-past-due",
        summary: "pause registry free of overdue pauses and malformed lines",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "kernel-oom",
        summary: "no new kernel OOM kills in fleet.slice or agents.slice",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "dead-lead",
        summary: "lead seats free of failed delivery streaks, API errors, and >85% context",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "baseload-switch-log",
        summary: "autoswitch log fresh and free of RED/NO TARGET markers",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::OwnerAndFleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "hog-tool-child",
        summary: "orphan high-CPU tool children (report-only; auto-kill disabled)",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "service-restart-loop",
        summary: "user services free of auto-restart and NRestarts spikes",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::OwnerAndFleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "login-expiry",
        summary: "live non-proxied refresh tokens outside expiry warning window",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "hub-power-on-ac",
        summary: "host AC power online and USB-PD contract above draw",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::Owner,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "board-unowned-red",
        summary: "board digest free of standing FAIL, DISAGREE, UNKNOWN, or rested-owner findings",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FleetLead,
        units: &[],
        self_probe: false,
        every_s: None,
    },
    IncidentSpec {
        id: "land-flow-speed",
        summary: "land queue stall, landed-per-hour and red-train-gate bars over scripts/land-flow's JSON",
        repair_tier: None,
        fallback_tier: None,
        owner: AlertOwner::FabLead,
        units: &["fleet-land-flow.timer"],
        self_probe: false,
        every_s: None,
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReading {
    pub status: Status,
    pub detail: String,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub stomper: Option<String>,
    #[serde(default)]
    pub meta: Option<Value>,
}

impl ProbeReading {
    pub fn green(detail: impl Into<String>) -> Self {
        Self { status: Status::Green, detail: detail.into(), timed_out: false, stomper: None, meta: None }
    }
    pub fn red(detail: impl Into<String>) -> Self {
        Self { status: Status::Red, detail: detail.into(), timed_out: false, stomper: None, meta: None }
    }
    pub fn red_timeout(detail: impl Into<String>) -> Self {
        Self { status: Status::Red, detail: detail.into(), timed_out: true, stomper: None, meta: None }
    }
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self { status: Status::Unknown, detail: detail.into(), timed_out: false, stomper: None, meta: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairResult {
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PressureReading {
    pub io_full_avg10: f64,
    pub memory_full_avg10: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairAttempt {
    pub at: f64,
    pub tier: RepairTier,
    pub what: String,
    pub repair_ok: bool,
    pub repair_detail: String,
    pub post_status: Status,
    pub post_detail: String,
    pub effective_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertEvent {
    pub at: f64,
    pub incident: String,
    pub owner: AlertOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_seat: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentRowSnapshot {
    pub id: String,
    pub status: Status,
    pub detail: String,
    pub owner: AlertOwner,
    pub repair_tier: Option<RepairTier>,
    pub tries_in_window: usize,
    pub paged: bool,
    pub held_reason: Option<String>,
    pub last_probe_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentSnapshot {
    pub mounted: bool,
    pub enabled: bool,
    pub effects_enabled: bool,
    pub mode: String,
    pub updated_at: f64,
    pub pass_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_error: Option<String>,
    pub rows: Vec<IncidentRowSnapshot>,
}

pub type SharedIncidentSnapshot = Arc<Mutex<Option<IncidentSnapshot>>>;

/// Lock-free discharge predicate over the published snapshot (`SharedIncidentSnapshot`), never acquiring
/// the engine's main mutex (so slow probes in flight never block flip discharge checks).
pub fn snapshot_is_green(snapshot: &SharedIncidentSnapshot, key: &str) -> bool {
    snapshot
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.rows.iter().any(|r| r.id == key && r.status == Status::Green)))
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct QuotaRoom {
    pub pool: String,
    pub room_pct: Option<f64>,
    pub burn_pct_h: Option<f64>,
    pub reset_in_s: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct LeadSample {
    pub seat: String,
    pub trailing_failed_deliveries: usize,
    pub newest_api_error: bool,
    pub context_pct: Option<f64>,
    pub rewind_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct HogCandidate {
    pub pid: u32,
    pub age_s: f64,
    pub cpu_pct: f64,
    pub label: String,
}

pub type ProbeFn = Arc<dyn Fn(&str, f64) -> ProbeReading + Send + Sync>;
pub type RepairFn = Arc<dyn Fn(&str, RepairTier, f64) -> RepairResult + Send + Sync>;
pub type PressureFn = Arc<dyn Fn() -> Option<PressureReading> + Send + Sync>;
pub type BoolFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type UnitUptimeFn = Arc<dyn Fn(&str, f64) -> Option<f64> + Send + Sync>;
pub type AlertFn = Arc<dyn Fn(&AlertEvent) -> bool + Send + Sync>;
pub type FlipHoldFn = Arc<dyn Fn(&str, f64, f64) -> bool + Send + Sync>;
pub type QuotaRoomsFn = Arc<dyn Fn(f64) -> Result<Vec<QuotaRoom>, String> + Send + Sync>;
pub type LeadSamplesFn = Arc<dyn Fn() -> Result<Vec<LeadSample>, String> + Send + Sync>;
pub type VitalsReadingFn = Arc<dyn Fn(f64) -> ProbeReading + Send + Sync>;
pub type LoginCredPathsFn = Arc<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync>;
pub type HogCandidatesFn = Arc<dyn Fn(f64) -> Result<Vec<HogCandidate>, String> + Send + Sync>;
pub type BoardDigestFn = Arc<dyn Fn(f64) -> Result<Value, String> + Send + Sync>;
pub type SeatRestedFn = Arc<dyn Fn(&str, f64) -> Option<bool> + Send + Sync>;

#[derive(Clone, Default)]
pub struct IncidentSeams {
    pub probe_overrides: BTreeMap<String, ProbeFn>,
    pub repair_overrides: BTreeMap<String, RepairFn>,
    pub pressure: Option<PressureFn>,
    pub socket_hello: Option<BoolFn>,
    pub handing_over: Option<BoolFn>,
    pub flip_in_progress: Option<BoolFn>,
    pub flip_hold: Option<FlipHoldFn>,
    pub unit_uptime_s: Option<UnitUptimeFn>,
    pub alert: Option<AlertFn>,
    pub audit_log_path: Option<PathBuf>,
    pub lock_path: Option<PathBuf>,
    pub agent_grok_bin: Option<PathBuf>,
    pub agent_local_bin: Option<PathBuf>,
    pub hook_homes: Option<Vec<PathBuf>>,
    pub only_ids: Option<Vec<String>>,
    pub chat_dir: Option<PathBuf>,
    pub front_state_root: Option<PathBuf>,
    pub loopback_health_addr: Option<String>,
    pub tailnet_probe_addr: Option<String>,
    pub tailnet_rebind: Option<Arc<dyn Fn() -> Result<String, String> + Send + Sync>>,
    pub restart_residents: Option<Arc<dyn Fn() -> Result<String, String> + Send + Sync>>,
    pub sync_hook_homes: Option<Arc<dyn Fn() -> Result<String, String> + Send + Sync>>,
    pub keeper_overdue: Option<Arc<dyn Fn(f64) -> ProbeReading + Send + Sync>>,
    pub quota_rooms: Option<QuotaRoomsFn>,
    pub lead_samples: Option<LeadSamplesFn>,
    pub vitals_reading: Option<VitalsReadingFn>,
    pub login_cred_paths: Option<LoginCredPathsFn>,
    pub hog_candidates: Option<HogCandidatesFn>,
    pub board_digest: Option<BoardDigestFn>,
    pub seat_is_rested: Option<SeatRestedFn>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct EpisodeState {
    #[serde(default)]
    opened_at: Option<f64>,
    #[serde(default)]
    fail_reads: u32,
    #[serde(default)]
    first_fail_at: Option<f64>,
    #[serde(default)]
    last_fail_at: Option<f64>,
    #[serde(default)]
    green_since: Option<f64>,
    #[serde(default)]
    paged: bool,
    #[serde(default)]
    try_log: Vec<RepairAttempt>,
    #[serde(default)]
    last_repaired_at: Option<f64>,
    #[serde(default)]
    last_stomper: Option<String>,
    #[serde(default)]
    tier2_attempted_in_episode: bool,
}

const BOARD_FINDINGS_MAX: usize = 256;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BoardFindingState {
    first_seen_at: f64,
    last_seen_at: f64,
    #[serde(default)]
    paged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paged_target: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct EpisodeStore {
    v: u32,
    episodes: BTreeMap<String, EpisodeState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    board_findings: BTreeMap<String, BoardFindingState>,
}

impl EpisodeState {
    fn recent_tries(&self, now: f64) -> Vec<&RepairAttempt> {
        self.try_log
            .iter()
            .filter(|a| (now - a.at) <= TRY_WINDOW_S && a.at <= now + 60.0)
            .collect()
    }

    fn prune_old_tries(&mut self, now: f64) {
        self.try_log.retain(|a| (now - a.at) <= TRY_WINDOW_S * 2.0);
    }

    fn clear_episode(&mut self) {
        self.opened_at = None;
        self.fail_reads = 0;
        self.first_fail_at = None;
        self.last_fail_at = None;
        self.green_since = None;
        self.paged = false;
        self.tier2_attempted_in_episode = false;
        // Keep `try_log`, `last_repaired_at`, and `last_stomper` durable for the 6h try cap and 24h anti-fight!
    }
}

pub struct IncidentEngine {
    global: PathBuf,
    state_root: PathBuf,
    started_at: f64,
    pass_count: u64,
    seams: IncidentSeams,
    store: EpisodeStore,
    episodes_loaded_file: Option<String>,
    episodes_corrupt: Option<String>,
    last_status: BTreeMap<String, Status>,
    last_probed_at: BTreeMap<String, f64>,
    cached_readings: BTreeMap<String, ProbeReading>,
    in_self_probe_grace: BTreeSet<String>,
    resumed: BTreeSet<String>,
    reprobe_due: BTreeMap<String, f64>,
    flip_reprobe_due: BTreeMap<String, f64>,
    oom_prev: BTreeMap<String, u64>,
    restarts_prev: BTreeMap<String, u64>,
    signing_cursors: BTreeMap<String, fleetd_chat::store::RoomVerifyCursor>,
}

type ActiveSeatRecordsMap = BTreeMap<String, serde_json::Map<String, Value>>;

/// Per-pass lazy cache of expensive host snapshots (e.g. `systemctl --user list-units`,
/// `pauses.jsonl`, active seat records) shared across probes in one `run_pass` and dropped when the pass ends.
#[derive(Default)]
struct PassUnitCache {
    user_units: Option<crate::doctor_estate::Units>,
    pause_registries: BTreeMap<PathBuf, crate::incidents_probes::PauseRegistryLoad>,
    active_seat_records: Option<Result<ActiveSeatRecordsMap, String>>,
}

impl PassUnitCache {
    fn user_units(&mut self) -> &crate::doctor_estate::Units {
        self.user_units.get_or_insert_with(crate::doctor_estate::user_units)
    }

    fn pause_registry(&mut self, path: &Path) -> &crate::incidents_probes::PauseRegistryLoad {
        self.pause_registries
            .entry(path.to_path_buf())
            .or_insert_with(|| crate::incidents_probes::load_pause_registry(path))
    }

    fn active_seat_records(
        &mut self,
        global: &Path,
        front_state_root: Option<&Path>,
    ) -> &Result<ActiveSeatRecordsMap, String> {
        self.active_seat_records.get_or_insert_with(|| {
            let (fleet_global, _, _) = crate::estate_roots(global);
            crate::incidents_probes::discover_active_seat_records(&fleet_global, front_state_root)
        })
    }

    fn timer_failed_inputs(
        &mut self,
        pause_path: &Path,
    ) -> (&crate::doctor_estate::Units, &crate::incidents_probes::PauseRegistryLoad) {
        let units = self.user_units.get_or_insert_with(crate::doctor_estate::user_units);
        let pauses = self
            .pause_registries
            .entry(pause_path.to_path_buf())
            .or_insert_with(|| crate::incidents_probes::load_pause_registry(pause_path));
        (&*units, &*pauses)
    }
}

impl IncidentEngine {
    pub fn new(global: PathBuf, state_root: PathBuf, started_at: f64, seams: IncidentSeams) -> Self {
        let mut engine = Self {
            global,
            state_root,
            started_at,
            pass_count: 0,
            seams,
            store: EpisodeStore { v: 1, episodes: BTreeMap::new(), board_findings: BTreeMap::new() },
            episodes_loaded_file: None,
            episodes_corrupt: None,
            last_status: BTreeMap::new(),
            last_probed_at: BTreeMap::new(),
            cached_readings: BTreeMap::new(),
            in_self_probe_grace: BTreeSet::new(),
            resumed: BTreeSet::new(),
            reprobe_due: BTreeMap::new(),
            flip_reprobe_due: BTreeMap::new(),
            oom_prev: BTreeMap::new(),
            restarts_prev: BTreeMap::new(),
            signing_cursors: BTreeMap::new(),
        };
        engine.load_episodes("incident-episodes.json");
        engine
    }

    fn episode_path(&self, file_name: &str) -> PathBuf {
        let name = if file_name.trim().is_empty() { "incident-episodes.json" } else { file_name };
        self.state_root.join(name)
    }

    fn audit_log_path(&self) -> PathBuf {
        self.seams
            .audit_log_path
            .clone()
            .unwrap_or_else(|| self.state_root.join("incident-repairs.jsonl"))
    }

    fn lock_path(&self) -> PathBuf {
        self.seams
            .lock_path
            .clone()
            .unwrap_or_else(|| self.state_root.join("incident-repair.lock"))
    }

    fn load_episodes(&mut self, file_name: &str) {
        let key = if file_name.trim().is_empty() {
            "incident-episodes.json".to_string()
        } else {
            file_name.to_string()
        };
        self.episodes_loaded_file = Some(key.clone());
        let path = self.episode_path(&key);
        match read_regular(&path) {
            Ok(bytes) => match serde_json::from_slice::<EpisodeStore>(&bytes) {
                Ok(store) => {
                    self.store = store;
                    self.episodes_corrupt = None;
                }
                Err(e) => {
                    self.episodes_corrupt = Some(format!(
                        "episode ledger corrupt ({}: {e}) — repairs held",
                        path.display()
                    ));
                }
            },
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.store = EpisodeStore {
                    v: 1,
                    episodes: BTreeMap::new(),
                    board_findings: BTreeMap::new(),
                };
                self.episodes_corrupt = None;
            }
            Err(e) => {
                self.episodes_corrupt = Some(format!(
                    "episode ledger unreadable ({}: {e}) — repairs held",
                    path.display()
                ));
            }
        }
    }

    fn save_episodes(&self, file_name: &str, max_bytes: usize) -> Result<(), String> {
        if let Some(err) = &self.episodes_corrupt {
            return Err(err.clone());
        }
        let path = self.episode_path(file_name);
        let bytes = serde_json::to_vec_pretty(&self.store).map_err(|e| e.to_string())?;
        if max_bytes > 0 && bytes.len() > max_bytes {
            return Err(format!("episode store {} bytes exceeds budget {max_bytes}", bytes.len()));
        }
        atomic_write_bytes(&path, &bytes).map_err(|e| e.to_string())
    }

    fn append_audit_row(&self, row: &Value) -> Result<(), String> {
        let path = self.audit_log_path();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut f = fleetd_infra::fs::open_no_follow(
            &path,
            OpenOptions::new().create(true).append(true),
            true,
        )
        .map_err(|e| format!("open {}: {e}", path.display()))?;
        let line = serde_json::to_string(row).map_err(|e| e.to_string())?;
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        f.write_all(b"\n").map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())
    }

    /// Hand an incident back from a release-flip hold (`incident-resume` remedy).
    pub fn resume(&mut self, key: &str) -> String {
        self.resumed.insert(key.to_string());
        format!("{key} resumed for next incident pass")
    }

    fn entry_cadence_s(&self, spec: &IncidentSpec, settings: &Settings) -> f64 {
        let floor = settings.int("incidents.scheduler_floor_s").max(1) as f64;
        let default_every = (settings.int("incidents.every_s").max(1) as f64).max(floor);
        let red_reprobe = (settings.int("incidents.red_reprobe_s").max(1) as f64).max(floor);
        let signing_min = settings.int("incidents.signing_wake_min_s").max(0) as f64;
        let mut base = spec.every_s.unwrap_or(default_every).max(floor);
        if spec.id == "chat-signing-gap" {
            base = base.max(signing_min);
        }
        if spec.repair_tier.is_some()
            && (self.last_status.get(spec.id) == Some(&Status::Red)
                || self.in_self_probe_grace.contains(spec.id))
        {
            red_reprobe.min(base).max(floor)
        } else {
            base
        }
    }

    /// Earliest next wake delay across all selected incidents honoring per-incident cadences,
    /// `incidents.scheduler_floor_s`, `incidents.reprobe_s`, and `incidents.flip_reprobe_s`.
    pub fn next_wake_s(&self, settings: &Settings, now: f64) -> f64 {
        let floor = settings.int("incidents.scheduler_floor_s").max(1) as f64;
        let default_every = (settings.int("incidents.every_s").max(1) as f64).max(floor);
        let self_probe_grace_s = settings.int("incidents.self_probe_grace_s").max(0) as f64;
        let mut min_wait = default_every;
        for spec in ENTRIES {
            if let Some(only) = &self.seams.only_ids {
                if !only.iter().any(|x| x == spec.id) {
                    continue;
                }
            }
            let cadence = self.entry_cadence_s(spec, settings);
            let wait = match self.last_probed_at.get(spec.id) {
                None => floor,
                Some(&last) => {
                    let mut w = (last + cadence - now).max(floor);
                    if self.in_self_probe_grace.contains(spec.id) && self_probe_grace_s > 0.0 {
                        let grace_left = (self.started_at + self_probe_grace_s - now).max(floor);
                        w = w.min(grace_left);
                    }
                    if let Some(&due_at) = self.reprobe_due.get(spec.id) {
                        w = w.min((due_at - now).max(floor));
                    }
                    if let Some(&due_at) = self.flip_reprobe_due.get(spec.id) {
                        w = w.min((due_at - now).max(floor));
                    }
                    w
                }
            };
            if wait < min_wait {
                min_wait = wait;
            }
        }
        min_wait.clamp(floor, default_every)
    }

    fn deliver_alert_to(
        seams: &IncidentSeams,
        now: f64,
        incident: &str,
        owner: AlertOwner,
        target_seat: Option<String>,
        text: String,
    ) -> bool {
        let ev = AlertEvent {
            at: now,
            incident: incident.to_string(),
            owner,
            target_seat,
            text,
        };
        if let Some(cb) = &seams.alert {
            cb(&ev)
        } else {
            eprintln!("fleetd-incidents: alert [{:?}] {}: {}", ev.owner, ev.incident, ev.text);
            true
        }
    }

    fn deliver_alert(seams: &IncidentSeams, now: f64, incident: &str, owner: AlertOwner, text: String) -> bool {
        Self::deliver_alert_to(seams, now, incident, owner, None, text)
    }

    fn send_alert(&self, now: f64, incident: &str, owner: AlertOwner, text: String) -> bool {
        Self::deliver_alert(&self.seams, now, incident, owner, text)
    }

    fn host_under_pressure(&self) -> Option<String> {
        let reading = match &self.seams.pressure {
            Some(f) => f(),
            None => crate::incidents_probes::live_host_pressure(),
        }?;
        if reading.io_full_avg10 > PRESSURE_FULL_AVG10_BAR
            || reading.memory_full_avg10 > PRESSURE_FULL_AVG10_BAR
        {
            Some(format!(
                "io full avg10={:.1}%, memory full avg10={:.1}%",
                reading.io_full_avg10, reading.memory_full_avg10
            ))
        } else {
            None
        }
    }

    fn is_dark(&self, spec: &IncidentSpec, darks: &[DarkRecord], now: f64) -> bool {
        if dark_covers(darks, None, Some(spec.id), now).is_some() {
            return true;
        }
        spec.units
            .iter()
            .any(|u| dark_covers(darks, Some(u), None, now).is_some())
    }

    fn probe_entry(
        &mut self,
        spec: &IncidentSpec,
        settings: &Settings,
        now: f64,
        pass_units: &mut PassUnitCache,
    ) -> ProbeReading {
        if let Some(f) = self.seams.probe_overrides.get(spec.id) {
            return f(spec.id, now);
        }
        let timeout = fleetd_infra::time::safe_duration_secs(
            (settings.int("incidents.probe_timeout_s").max(1)) as f64,
        );
        match spec.id {
            "agent-link-stomped" => {
                let (grok, local) = self.agent_link_paths();
                probe_agent_link(&grok, &local)
            }
            "seat-skills-link" => {
                let records =
                    pass_units.active_seat_records(&self.global, self.seams.front_state_root.as_deref());
                crate::incidents_probes::probe_seat_skills_links_live_with_records(
                    &self.global,
                    records,
                    settings,
                )
            }
            "early-hooks" => match &self.seams.hook_homes {
                Some(homes) => {
                    let active_map = pass_units
                        .active_seat_records(&self.global, self.seams.front_state_root.as_deref())
                        .as_ref()
                        .ok();
                    let active = crate::incidents_probes::filter_active_hook_homes_with_records(
                        homes,
                        &self.global,
                        self.seams.front_state_root.as_deref(),
                        active_map,
                    );
                    probe_hook_homes_drift(&active)
                }
                None => ProbeReading::unknown("not read: hook homes not configured"),
            },
            "web-chat-down" => match &self.seams.loopback_health_addr {
                Some(addr) => Self::probe_health_endpoint(addr, timeout, settings),
                None => ProbeReading::unknown("not read: loopback console probe not bound"),
            },
            "console-tailnet-down" => match &self.seams.tailnet_probe_addr {
                Some(addr) => Self::probe_health_endpoint(addr, timeout, settings),
                None => ProbeReading::unknown("not read: tailnet door not configured"),
            },
            "baseload-switch-log" => {
                let fname = settings.text("autoswitch.log_file");
                let path = self.state_root.join(if fname.is_empty() { "autoswitch.log" } else { &fname });
                let tail = settings.int("incidents.file_tail_bytes").max(256) as u64;
                probe_baseload_switch_log(&path, 900.0, tail, now)
            }
            "hub-power-on-ac" => {
                #[cfg(target_os = "linux")]
                {
                    probe_hub_power_on_ac(Path::new("/sys/class/power_supply"))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    ProbeReading::unknown("not read: power_supply check unsupported on non-Linux")
                }
            }
            "paused-past-due" => {
                let fname = settings.text("pause.registry_file");
                let path = self.state_root.join(if fname.is_empty() { "pauses.jsonl" } else { &fname });
                let fenced = crate::incidents_probes::fenced_legacy_units(settings);
                let loaded = pass_units.pause_registry(&path);
                crate::incidents_probes::probe_paused_past_due_live_loaded(loaded, now, &fenced, timeout)
            }
            "quota-underburn" => {
                let lead_s = settings.int("incidents.quota_underburn_lead_s").max(0) as f64;
                let pct = settings.number("incidents.quota_underburn_pct");
                match &self.seams.quota_rooms {
                    Some(f) => match f(now) {
                        Ok(rooms) => probe_quota_underburn(&rooms, lead_s, pct),
                        Err(why) => ProbeReading::unknown(format!("not read: {why}")),
                    },
                    None => ProbeReading::unknown("not read: quota headroom source not bound"),
                }
            }
            "chat-signing-gap" => match &self.seams.chat_dir {
                Some(cd) => {
                    let exempt = settings.words("incidents.signing_exempt");
                    // The front's own store: its state root (keys, admin key) and the fleet global as settings root.
                    let chat_state_root = self
                        .seams
                        .front_state_root
                        .as_deref()
                        .unwrap_or(&self.state_root);
                    let proof_bytes = settings.int("incidents.cursor_proof_bytes").clamp(32, 4096) as usize;
                    let cursor_bytes = settings.int("incidents.cursor_bytes").max(1) as u64;
                    crate::incidents_probes::probe_chat_signing_gap_incremental(
                        cd,
                        chat_state_root,
                        &self.global,
                        &exempt,
                        86_400.0,
                        now,
                        proof_bytes,
                        cursor_bytes,
                        &mut self.signing_cursors,
                    )
                }
                None => ProbeReading::unknown("not read: chat store not bound"),
            },
            "timer-failed" => match &self.seams.chat_dir {
                Some(_) => {
                    let fname = settings.text("pause.registry_file");
                    let pause_path = self
                        .global
                        .join(".state")
                        .join(if fname.is_empty() { "pauses.jsonl" } else { &fname });
                    let (units, pauses) = pass_units.timer_failed_inputs(&pause_path);
                    let limits = crate::incidents_probes::TimerCensusLimits::from_settings(settings);
                    crate::incidents_probes::probe_timer_failed_live_with_pauses(
                        &self.global,
                        settings,
                        now,
                        limits,
                        units,
                        Some(pauses),
                    )
                }
                None => ProbeReading::unknown("not read: estate timers check not bound"),
            },
            "early-units" => match &self.seams.chat_dir {
                Some(_) => {
                    let units = pass_units.user_units();
                    crate::incidents_probes::probe_dropped_units_live(units)
                }
                None => ProbeReading::unknown("not read: dropped units check not bound"),
            },
            "service-restart-loop" => {
                let live_units = pass_units.user_units().as_ref().ok();
                let limits = crate::incidents_probes::TimerCensusLimits::from_settings(settings);
                crate::incidents_probes::probe_service_restart_loop(
                    &mut self.restarts_prev,
                    3,
                    limits,
                    live_units,
                )
            }
            "kernel-oom" => {
                let slices = settings.words("incidents.vitals.slices");
                let names: Vec<String> = if slices.is_empty() {
                    vec!["fleet.slice".into(), "agents.slice".into()]
                } else {
                    slices
                };
                let pairs: Vec<(String, u64)> = names
                    .iter()
                    .filter_map(|s| crate::incidents_probes::read_slice_oom_kills(s).map(|n| (s.clone(), n)))
                    .collect();
                let refs: Vec<(&str, u64)> = pairs.iter().map(|(s, n)| (s.as_str(), *n)).collect();
                if refs.is_empty() {
                    ProbeReading::unknown("not read: cgroup memory.events unavailable on this host")
                } else {
                    probe_kernel_oom(&refs, &mut self.oom_prev)
                }
            }
            "dead-lead" => {
                let failed_bar = settings.int("incidents.dead_lead_failed_deliveries").max(1) as usize;
                let ctx_bar = settings.number("incidents.dead_lead_context_pct");
                match &self.seams.lead_samples {
                    Some(f) => match f() {
                        Ok(leads) => probe_dead_lead(&leads, failed_bar, ctx_bar),
                        Err(why) => ProbeReading::unknown(format!("not read: {why}")),
                    },
                    None => ProbeReading::unknown("not read: lead seat sampler not bound"),
                }
            }
            "trunk-keeper-overdue" => match &self.seams.keeper_overdue {
                Some(f) => f(now),
                None => ProbeReading::unknown("not read: trunk keeper source not bound"),
            },
            "resident-vitals" => match &self.seams.vitals_reading {
                Some(f) => f(now),
                None => ProbeReading::unknown("not read: stack_pass vitals source not bound"),
            },
            "login-expiry" => {
                let mut creds: Vec<(String, PathBuf)> = match &self.seams.login_cred_paths {
                    Some(f) => f(),
                    None => Vec::new(),
                };
                if let Ok(entries) = std::fs::read_dir(self.global.join("seats")) {
                    for entry in entries.flatten() {
                        let c = entry.path().join(".credentials.json");
                        if c.is_file() {
                            creds.push((entry.file_name().to_string_lossy().into_owned(), c));
                        }
                    }
                }
                probe_login_expiry(&creds, 259_200.0, now)
            }
            "hog-tool-child" => match &self.seams.hog_candidates {
                Some(f) => match f(now) {
                    Ok(cands) => probe_hog_tool_child(&cands, 1800.0, 50.0),
                    Err(why) => ProbeReading::unknown(why),
                },
                None => ProbeReading::unknown("not read: hog-tool-child scanner not bound"),
            },
            "board-unowned-red" => self.probe_board_unowned_red(settings, now, timeout),
            "land-flow-speed" => {
                let raw = settings.text("incidents.land_flow.path");
                let raw = if raw.trim().is_empty() {
                    "~/.cache/pack-vitals/land-flow.json".to_string()
                } else {
                    raw
                };
                let path = crate::gc_retain::expand_user(raw.trim());
                let bars = LandFlowBars {
                    max_age_s: settings.int("incidents.land_flow.max_age_s").max(0) as f64,
                    oldest_bar_min: settings.number("incidents.land_flow.oldest_bar_min"),
                    landed_per_h_min: settings.number("incidents.land_flow.landed_per_h_min"),
                    train_red_max: settings.number("incidents.land_flow.train_red_max"),
                };
                Self::probe_land_flow_file(&path, &bars, settings, now)
            }
            _ => ProbeReading::unknown("no probe bound"),
        }
    }

    fn http_probe_max_bytes(settings: &Settings) -> u64 {
        let configured = u64::try_from(settings.int("incidents.document_max_bytes")).unwrap_or(0);
        configured.max(crate::incidents_probes::DEFAULT_HTTP_JSON_MAX_BYTES)
    }

    /// `land-flow-speed`: read the JSON `scripts/land-flow` writes (bounded, no-follow) and grade it
    /// with [`probe_land_flow`]; the file's own `now` epoch is the freshness clock, its mtime the
    /// fallback when the document carries none.
    fn probe_land_flow_file(path: &Path, bars: &LandFlowBars, settings: &Settings, now: f64) -> ProbeReading {
        let cap = u64::try_from(settings.int("incidents.document_max_bytes")).unwrap_or(0).max(1024);
        let (bytes, _cut, meta) = match fleetd_infra::fs::read_no_follow_meta(path, cap, false) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return ProbeReading::unknown(format!("not read: {} absent", path.display()));
            }
            Err(e) => {
                return ProbeReading::unknown(format!("not read: {}: {e}", path.display()));
            }
        };
        let file_age_s = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| now - d.as_secs_f64());
        let doc: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return ProbeReading::unknown(format!("not read: {} is not JSON", path.display())),
        };
        if !doc.is_object() {
            return ProbeReading::unknown(format!("not read: {} is not a JSON object", path.display()));
        }
        probe_land_flow(&doc, file_age_s, bars, now)
    }

    fn probe_health_endpoint(addr: &str, timeout: std::time::Duration, settings: &Settings) -> ProbeReading {
        let cap = Self::http_probe_max_bytes(settings);
        if cap <= crate::incidents_probes::DEFAULT_HTTP_JSON_MAX_BYTES {
            crate::incidents_probes::probe_http_json(addr, "/health?format=json", timeout)
        } else {
            crate::incidents_probes::probe_http_json_bounded(addr, "/health?format=json", timeout, cap)
        }
    }

    fn probe_board_unowned_red(
        &mut self,
        settings: &Settings,
        now: f64,
        timeout: std::time::Duration,
    ) -> ProbeReading {
        let doc = if let Some(f) = &self.seams.board_digest {
            match f(now) {
                Ok(v) => v,
                Err(why) => return ProbeReading::unknown(format!("not read: {why}")),
            }
        } else if let Some(addr) = &self.seams.loopback_health_addr {
            let max_bytes = Self::http_probe_max_bytes(settings);
            match crate::incidents_probes::fetch_http_json(addr, "/progress?format=json", timeout, max_bytes) {
                Ok(v) => v,
                Err(crate::incidents_probes::HttpJsonError::NotFound(msg)) => {
                    return ProbeReading::unknown(format!("not read: /progress disabled ({msg})"));
                }
                Err(crate::incidents_probes::HttpJsonError::Timeout(msg)) => {
                    let mut r = ProbeReading::unknown(format!("not read: {msg}"));
                    r.timed_out = true;
                    return r;
                }
                Err(
                    crate::incidents_probes::HttpJsonError::InvalidAddr(msg)
                    | crate::incidents_probes::HttpJsonError::Failed(msg),
                ) => {
                    return ProbeReading::unknown(format!("not read: {msg}"));
                }
            }
        } else {
            return ProbeReading::unknown("not read: board digest source not bound");
        };

        let seat_rest_cb = self.seams.seat_is_rested.as_ref();
        let is_rested = |seat: &str| seat_rest_cb.and_then(|cb| cb(seat, now));
        let board_owners = parse_board_owners(&settings.words(BOARD_OWNERS_SETTING));
        let findings = extract_board_findings(&doc, &is_rested, &board_owners);

        let present: BTreeSet<String> = findings.iter().map(|f| f.id.clone()).collect();
        self.store.board_findings.retain(|k, _| present.contains(k));

        let threshold_s = settings.int("incidents.board_unowned_red_after_s").max(0) as f64;
        let mut standing_desc: Vec<String> = Vec::new();
        let mut pending_count = 0usize;
        let mut owned_count = 0usize;
        // Group unpaged standing findings by routing target: `Some(live_owner)` or `None` (lead).
        let mut pages_by_target: BTreeMap<Option<String>, (Vec<String>, Vec<String>)> = BTreeMap::new();

        for f in &findings {
            let entry = if let Some(existing) = self.store.board_findings.get_mut(&f.id) {
                existing.last_seen_at = now;
                existing
            } else if self.store.board_findings.len() < BOARD_FINDINGS_MAX {
                self.store.board_findings.entry(f.id.clone()).or_insert(BoardFindingState {
                    first_seen_at: now,
                    last_seen_at: now,
                    paged: false,
                    paged_target: None,
                })
            } else {
                continue;
            };

            let recorded_live_owner = f.owner_recorded
                && f.owner
                    .as_deref()
                    .is_some_and(|seat| !f.owner_rested && is_rested(seat) != Some(true));
            if recorded_live_owner {
                owned_count += 1;
                entry.paged = false;
                entry.paged_target = None;
                continue;
            }

            let age_s = (now - entry.first_seen_at).max(0.0);
            if age_s + 1e-6 < threshold_s {
                pending_count += 1;
                continue;
            }

            let target_seat = match &f.owner {
                Some(seat) if !f.owner_rested && is_rested(seat) != Some(true) => Some(seat.clone()),
                _ => None,
            };
            let route_note = match (&f.owner, &target_seat) {
                (_, Some(live)) => format!("owner @{live}"),
                (Some(rested), None) => format!("owner {rested} rested -> lead"),
                (None, None) => "unowned -> lead".to_string(),
            };
            let line = format!("{} (standing {:.0}s, {route_note})", f.summary, age_s);
            standing_desc.push(line.clone());

            if !entry.paged || entry.paged_target != target_seat {
                let bucket = pages_by_target.entry(target_seat).or_default();
                bucket.0.push(f.id.clone());
                bucket.1.push(line);
            }
        }

        if standing_desc.is_empty() {
            if owned_count > 0 && pending_count > 0 {
                return ProbeReading::green(format!(
                    "board digest clean ({owned_count} owned red(s), {pending_count} finding(s) under {:.0}s threshold)",
                    threshold_s
                ));
            }
            if owned_count > 0 {
                return ProbeReading::green(format!(
                    "board digest clean ({owned_count} owned red(s))"
                ));
            }
            if pending_count == 0 {
                return ProbeReading::green("board digest clean");
            }
            return ProbeReading::green(format!(
                "board digest clean ({pending_count} finding(s) under {:.0}s threshold)",
                threshold_s
            ));
        }

        let summary_head: Vec<&str> = standing_desc.iter().take(6).map(String::as_str).collect();
        let extra = standing_desc.len().saturating_sub(summary_head.len());
        let detail = if extra > 0 {
            format!("{} (+{extra} more)", summary_head.join("; "))
        } else {
            summary_head.join("; ")
        };

        let pages_json: Vec<Value> = pages_by_target
            .into_iter()
            .map(|(target, (ids, lines))| {
                let shown: Vec<&str> = lines.iter().take(6).map(String::as_str).collect();
                let more = lines.len().saturating_sub(shown.len());
                let body = if more > 0 {
                    format!("{} (+{more} more)", shown.join("; "))
                } else {
                    shown.join("; ")
                };
                json!({
                    "target_seat": target,
                    "ids": ids,
                    "summary": body,
                })
            })
            .collect();

        let mut reading = ProbeReading::red(detail);
        reading.meta = Some(json!({ "board_pages": pages_json }));
        reading
    }

    fn agent_link_paths(&self) -> (PathBuf, PathBuf) {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let grok = self
            .seams
            .agent_grok_bin
            .clone()
            .unwrap_or_else(|| home.join(".grok/bin/agent"));
        let local = self
            .seams
            .agent_local_bin
            .clone()
            .unwrap_or_else(|| home.join(".local/bin/agent"));
        (grok, local)
    }

    fn run_repair(&self, spec: &IncidentSpec, tier: RepairTier, settings: &Settings, now: f64) -> RepairResult {
        if let Some(f) = self.seams.repair_overrides.get(spec.id) {
            return f(spec.id, tier, now);
        }
        match (spec.id, tier) {
            ("agent-link-stomped", RepairTier::Tier1LinksAndFiles) => {
                let (grok, local) = self.agent_link_paths();
                repair_agent_link(&grok, &local)
            }
            ("seat-skills-link", RepairTier::Tier1LinksAndFiles) => {
                crate::incidents_probes::repair_seat_skills_links_live(
                    &self.global,
                    self.seams.front_state_root.as_deref(),
                    settings,
                )
            }
            ("early-hooks", RepairTier::Tier1LinksAndFiles) => match &self.seams.sync_hook_homes {
                Some(f) => match f() {
                    Ok(detail) => RepairResult { ok: true, detail },
                    Err(detail) => RepairResult { ok: false, detail },
                },
                None => RepairResult { ok: false, detail: "no repair connected: hook-homes sync door not bound".into() },
            },
            ("console-tailnet-down", RepairTier::Tier2InProcessListener) => match &self.seams.tailnet_rebind {
                Some(f) => match f() {
                    Ok(detail) => RepairResult { ok: true, detail },
                    Err(detail) => RepairResult { ok: false, detail },
                },
                None => RepairResult { ok: false, detail: "no repair connected: tailnet rebinder not bound".into() },
            },
            ("console-tailnet-down" | "web-chat-down", RepairTier::Tier3Restart) => {
                match &self.seams.restart_residents {
                    Some(f) => match f() {
                        Ok(detail) => RepairResult { ok: true, detail },
                        Err(detail) => RepairResult { ok: false, detail },
                    },
                    None => RepairResult { ok: false, detail: "no repair connected: restart-residents door not bound".into() },
                }
            }
            _ => RepairResult { ok: false, detail: "no repair connected: no repair action for this tier".into() },
        }
    }

    fn flip_is_active(&self) -> bool {
        if let Some(f) = &self.seams.flip_in_progress {
            if f() {
                return true;
            }
        }
        crate::incidents_probes::is_lock_held(&self.global.join("current-resident-follow/lock"))
    }

    fn handing_over(&self) -> bool {
        self.seams.handing_over.as_ref().is_some_and(|f| f())
    }

    /// Execute one bounded resident incident pass enforcing all 7 repair-order invariants.
    pub fn run_pass(&mut self, settings: &Settings, now: f64) -> IncidentSnapshot {
        self.pass_count = self.pass_count.saturating_add(1);
        let enabled = settings.bool("incidents.enabled");
        let effects_enabled = settings.bool("incidents.effects_enabled");
        let episode_file = settings.text("incidents.episode_file");
        let episode_max_bytes = settings.int("incidents.episode_max_bytes").max(0) as usize;
        let clear_after_s = settings.int("incidents.clear_after_s").max(0) as f64;
        let self_probe_grace_s = settings.int("incidents.self_probe_grace_s").max(0) as f64;
        let remedy_retry_s = settings.int("incidents.remedy_retry_s").max(0) as f64;
        let cfg_tries = settings.int("incidents.remedy_tries").max(0) as usize;
        // Rule 4: hard cap of 2 tries in 6 hours (or lower if operator explicitly sets remedy_tries < 2).
        let max_tries = TRY_LIMIT_IN_WINDOW.min(cfg_tries);

        let wanted_ep_file = if episode_file.trim().is_empty() {
            "incident-episodes.json".to_string()
        } else {
            episode_file.clone()
        };
        if self.episodes_loaded_file.as_deref() != Some(wanted_ep_file.as_str()) {
            self.load_episodes(&wanted_ep_file);
        }

        let dark_path = dark_file_path(&self.global, Some(&settings.text("incidents.dark_file")));
        let darks = dark_live(&dark_path, now).unwrap_or_default();

        let specs: Vec<&IncidentSpec> = ENTRIES
            .iter()
            .filter(|s| {
                self.seams
                    .only_ids
                    .as_ref()
                    .is_none_or(|only| only.iter().any(|x| x == s.id))
            })
            .collect();

        // Phase 1: probe every selected entry and update episode state / pressure gate / dark state.
        let mut readings: BTreeMap<String, ProbeReading> = BTreeMap::new();
        let mut held_reasons: BTreeMap<String, String> = BTreeMap::new();
        let mut candidates: Vec<(RepairTier, &IncidentSpec)> = Vec::new();
        let mut pass_units = PassUnitCache::default();

        for spec in &specs {
            let id = spec.id.to_string();
            if self.is_dark(spec, &darks, now) {
                let r = ProbeReading {
                    status: Status::Planned,
                    detail: "declared dark (PLANNED); no repair or page".into(),
                    timed_out: false,
                    stomper: None,
                    meta: None,
                };
                self.last_status.insert(id.clone(), Status::Planned);
                self.last_probed_at.insert(id.clone(), now);
                self.cached_readings.insert(id.clone(), r.clone());
                self.in_self_probe_grace.remove(&id);
                self.reprobe_due.remove(&id);
                self.flip_reprobe_due.remove(&id);
                readings.insert(id, r);
                continue;
            }

            // Point 4: honor per-incident cadence; carry forward cached reading when not yet due.
            let cadence_s = self.entry_cadence_s(spec, settings);
            let grace_expired = self.in_self_probe_grace.contains(&id)
                && (self_probe_grace_s <= 0.0 || (now - self.started_at) >= self_probe_grace_s);
            let reprobe_ready = self.reprobe_due.get(&id).is_some_and(|&t| now >= t - 1e-6);
            let flip_reprobe_ready = self.flip_reprobe_due.get(&id).is_some_and(|&t| now >= t - 1e-6);
            let due = self.resumed.contains(&id)
                || grace_expired
                || reprobe_ready
                || flip_reprobe_ready
                || match self.last_probed_at.get(&id) {
                    None => true,
                    Some(&last) => (now - last) >= cadence_s - 1e-6,
                };
            if !due {
                if let Some(cached) = self.cached_readings.get(&id).cloned() {
                    readings.insert(id, cached);
                    continue;
                }
            }

            self.reprobe_due.remove(&id);
            self.flip_reprobe_due.remove(&id);
            let mut reading = self.probe_entry(spec, settings, now, &mut pass_units);
            self.last_probed_at.insert(id.clone(), now);

            // Rule 2 (pressure gate): probe timeout while host is short -> "cannot say" (UNKNOWN), NEVER RED!
            if reading.timed_out {
                if let Some(psi) = self.host_under_pressure() {
                    reading.status = Status::Unknown;
                    reading.detail = format!(
                        "cannot say: host under pressure ({psi}) while probe timed out ({})",
                        reading.detail
                    );
                }
            }

            // Startup self-probe grace window for loopback/tailnet console probes.
            if spec.self_probe
                && reading.status == Status::Red
                && self_probe_grace_s > 0.0
                && (now - self.started_at) < self_probe_grace_s
            {
                self.in_self_probe_grace.insert(id.clone());
                reading.status = Status::Unknown;
                reading.detail = format!(
                    "within self_probe_grace_s ({:.0}s / {:.0}s): {}",
                    now - self.started_at,
                    self_probe_grace_s,
                    reading.detail
                );
            } else {
                self.in_self_probe_grace.remove(&id);
            }

            self.last_status.insert(id.clone(), reading.status);
            self.cached_readings.insert(id.clone(), reading.clone());

            let ep = self.store.episodes.entry(id.clone()).or_default();
            ep.prune_old_tries(now);

            match reading.status {
                Status::Green => {
                    if ep.opened_at.is_some() {
                        let since = *ep.green_since.get_or_insert(now);
                        if clear_after_s <= 0.0 || (now - since) >= clear_after_s {
                            ep.clear_episode();
                        }
                    }
                    self.resumed.remove(&id);
                }
                Status::Unknown | Status::Planned => {
                    // UNKNOWN / cannot say does not advance fail_reads and does not clear an open episode.
                }
                Status::Red => {
                    ep.green_since = None;
                    if ep.opened_at.is_none() {
                        ep.opened_at = Some(now);
                    }
                    ep.fail_reads = ep.fail_reads.saturating_add(1);
                    if ep.first_fail_at.is_none() {
                        ep.first_fail_at = Some(now);
                    }
                    ep.last_fail_at = Some(now);
                    if let Some(stomper) = &reading.stomper {
                        ep.last_stomper = Some(stomper.clone());
                    }

                    // Non-repair sensor (or elsewhere-only seat-skills-link): latch ONE alert/row with explicit owner.
                    let elsewhere_only = reading
                        .meta
                        .as_ref()
                        .and_then(|m| m.get("elsewhere_only"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if spec.id == "board-unowned-red" {
                        if effects_enabled {
                            let pages = reading
                                .meta
                                .as_ref()
                                .and_then(|m| m.get("board_pages"))
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            for page in pages {
                                let target_seat = page
                                    .get("target_seat")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                let summary = page
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .unwrap_or(&reading.detail);
                                let msg = match &target_seat {
                                    Some(seat) => format!(
                                        "[ACT] @{seat} [incident {}] RED: {summary}",
                                        spec.id
                                    ),
                                    None => format!(
                                        "[ACT] [incident {}] RED: {summary}",
                                        spec.id
                                    ),
                                };
                                if Self::deliver_alert_to(
                                    &self.seams,
                                    now,
                                    spec.id,
                                    AlertOwner::FleetLead,
                                    target_seat.clone(),
                                    msg,
                                ) {
                                    ep.paged = true;
                                    for fid in page
                                        .get("ids")
                                        .and_then(Value::as_array)
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str)
                                    {
                                        if let Some(st) = self.store.board_findings.get_mut(fid) {
                                            st.paged = true;
                                            st.paged_target = target_seat.clone();
                                        }
                                    }
                                }
                            }
                        }
                    } else if spec.repair_tier.is_none() || elsewhere_only {
                        let needs_page = effects_enabled && !ep.paged;
                        if needs_page {
                            let msg = format!("[incident {}] RED: {}", spec.id, reading.detail);
                            if Self::deliver_alert(&self.seams, now, spec.id, spec.owner, msg) {
                                ep.paged = true;
                            }
                        }
                    } else if let Some(primary_tier) = spec.repair_tier {
                        // Rule 1: determine active tier (Tier 3 fallback ONLY after Tier 2 already attempted!).
                        let active_tier = if primary_tier == RepairTier::Tier2InProcessListener
                            && ep.tier2_attempted_in_episode
                        {
                            spec.fallback_tier.unwrap_or(primary_tier)
                        } else {
                            primary_tier
                        };
                        candidates.push((active_tier, *spec));
                    }
                }
            }
            readings.insert(id, reading);
        }

        // Phase 2: evaluate eligible repairs in CHEAPEST-FIRST order (Rule 1), executing AT MOST ONE (Rule 3).
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(b.1.id)));

        let mut acted_this_pass = false;
        let lock_file_path = self.lock_path();
        let mut hub_lock: Option<LockGuard> = None;

        for (tier, spec) in candidates {
            let id = spec.id.to_string();
            // Point 3: corrupt episode ledger fails CLOSED — never grant fresh tries or act!
            if let Some(err) = &self.episodes_corrupt {
                held_reasons.insert(id, err.clone());
                continue;
            }
            if acted_this_pass {
                held_reasons.insert(id, "deferred: hub-wide lock permits one repair per pass".into());
                continue;
            }
            if !effects_enabled {
                held_reasons.insert(id, "report-only (incidents.effects_enabled=false)".into());
                continue;
            }
            if self.handing_over() {
                held_reasons.insert(id, "held: front handover in progress".into());
                continue;
            }
            if self.flip_is_active() {
                held_reasons.insert(id, "held: release flip in progress".into());
                continue;
            }
            // Flip window hold (`Flips::hold` -> `incident-resume`), unless explicitly resumed.
            if !self.resumed.contains(&id) {
                let opened = self.store.episodes.get(&id).and_then(|e| e.opened_at).unwrap_or(now);
                if self.seams.flip_hold.as_ref().is_some_and(|f| f(&id, opened, now)) {
                    let flip_reprobe_s = settings.int("incidents.flip_reprobe_s").max(1) as f64;
                    self.flip_reprobe_due.insert(id.clone(), now + flip_reprobe_s);
                    held_reasons.insert(id, "held: release flip window (waiting for incident-resume)".into());
                    continue;
                }
            }

            // Rule 2: two failed looks at least 60 s apart.
            let (fail_reads, span_s, recent_n, last_try_at, last_repaired_at, already_paged, try_summaries) = {
                let ep = self.store.episodes.entry(id.clone()).or_default();
                let recent = ep.recent_tries(now);
                let span = ep.first_fail_at.map_or(0.0, |t0| (now - t0).max(0.0));
                let last_at = recent.last().map(|t| t.at);
                let summaries: Vec<String> = recent
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        format!(
                            "try {} ({:?}): {} -> post {} ({})",
                            i + 1,
                            t.tier,
                            t.repair_detail,
                            t.post_status.as_str(),
                            t.post_detail
                        )
                    })
                    .collect();
                (
                    ep.fail_reads,
                    span,
                    recent.len(),
                    last_at,
                    ep.last_repaired_at,
                    ep.paged,
                    summaries,
                )
            };

            if fail_reads < REPAIR_MIN_LOOKS || span_s < REPAIR_MIN_SPAN_S {
                held_reasons.insert(
                    id,
                    format!(
                        "waiting for 2 looks >= {:.0}s apart (looks={fail_reads}, span={:.0}s)",
                        REPAIR_MIN_SPAN_S, span_s
                    ),
                );
                continue;
            }

            // Rule 6 (`agent-link-stomped` 24-hour anti-fight): if re-stomped within 24h, post [ACT] row to lead instead of fighting!
            if spec.id == "agent-link-stomped" {
                if let Some(prev_at) = last_repaired_at {
                    if (now - prev_at) < AGENT_LINK_ANTIFIGHT_S {
                        held_reasons.insert(id.clone(), "anti-fight: re-stomped within 24h; paging lead".into());
                        if !already_paged {
                            let detail = readings.get(&id).map(|r| r.detail.as_str()).unwrap_or("stomped");
                            let msg = format!(
                                "[ACT] [incident agent-link-stomped] re-stomped within 24h (anti-fight: refusing to fight): {detail}"
                            );
                            if self.send_alert(now, spec.id, AlertOwner::FleetLead, msg) {
                                if let Some(ep) = self.store.episodes.get_mut(&id) {
                                    ep.paged = true;
                                }
                            }
                        }
                        continue;
                    }
                }
            }

            // Rule 4 + Meta's paging rule: durable 2-in-6h limit -> block & post [ACT] row to LEAD with BOTH tries
            // and what each left behind (NEVER buzz owner's phone on non-storms!).
            if recent_n >= max_tries {
                held_reasons.insert(
                    id.clone(),
                    format!("try limit reached ({recent_n} of {max_tries} in 6h)"),
                );
                if !already_paged {
                    let msg = format!(
                        "[ACT] [incident {}] repair halted after {recent_n}/{max_tries} tries in 6h: {}",
                        spec.id,
                        try_summaries.join(" | ")
                    );
                    if self.send_alert(now, spec.id, AlertOwner::FleetLead, msg) {
                        if let Some(ep) = self.store.episodes.get_mut(&id) {
                            ep.paged = true;
                        }
                    }
                }
                continue;
            }

            if let Some(last_at) = last_try_at {
                if remedy_retry_s > 0.0 && (now - last_at) < remedy_retry_s {
                    held_reasons.insert(
                        id,
                        format!("cooldown ({:.0}s / {:.0}s)", now - last_at, remedy_retry_s),
                    );
                    continue;
                }
            }

            // Rule 3 + Tier 3 restart guards: unit started < 5 min ago AND socket hello liveness check!
            if tier == RepairTier::Tier3Restart {
                if let Some(unit) = spec.units.first() {
                    if let Some(uptime_fn) = &self.seams.unit_uptime_s {
                        if let Some(up_s) = uptime_fn(unit, now) {
                            if up_s < UNIT_START_HOLD_S {
                                held_reasons.insert(
                                    id,
                                    format!(
                                        "held: {unit} started {:.0}s ago (< {:.0}s)",
                                        up_s, UNIT_START_HOLD_S
                                    ),
                                );
                                continue;
                            }
                        }
                    }
                }
                if self.seams.socket_hello.as_ref().is_some_and(|hello| hello()) {
                    held_reasons.insert(id, "held: front socket answers hello (slow, not down)".into());
                    continue;
                }
            }

            // Rule 3: acquire hub-wide exclusive repair lock.
            if hub_lock.is_none() {
                if let Some(parent) = lock_file_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    let _ = std::fs::create_dir_all(parent);
                }
                match LockGuard::try_exclusive(&lock_file_path) {
                    Ok(guard) => hub_lock = Some(guard),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        held_reasons.insert(id, "held: hub-wide repair lock busy".into());
                        break;
                    }
                    Err(e) => {
                        held_reasons.insert(id, format!("held: hub-wide repair lock error ({e})"));
                        break;
                    }
                }
            }

            let try_num = recent_n + 1;
            let why = readings
                .get(&id)
                .map(|r| r.detail.clone())
                .unwrap_or_else(|| "RED".into());

            // Rule 5: write durable pre-act audit row BEFORE executing the repair; failure REFUSES the repair!
            let before_row = json!({
                "phase": "before",
                "at": now,
                "incident": spec.id,
                "what": format!("{:?}", tier),
                "why": why,
                "try": try_num,
                "max_tries": max_tries,
                "tier": tier,
            });
            if let Err(e) = self.append_audit_row(&before_row) {
                held_reasons.insert(id, format!("refused: pre-act audit row write failed: {e}"));
                continue;
            }

            // Point 3: record & durably persist the try to `incident-episodes.json` BEFORE invoking `run_repair`
            // so a self-restart killing this very process cannot lose try 1!
            let pending_attempt = RepairAttempt {
                at: now,
                tier,
                what: format!("{:?}", tier),
                repair_ok: false,
                repair_detail: "in-flight (persisted before act)".into(),
                post_status: Status::Unknown,
                post_detail: "process ended or restarted before post-act record".into(),
                effective_ok: false,
            };
            let prev_tier2_flag = self
                .store
                .episodes
                .get(&id)
                .is_some_and(|e| e.tier2_attempted_in_episode);
            let attempt_idx = {
                let ep = self.store.episodes.entry(id.clone()).or_default();
                ep.try_log.push(pending_attempt);
                if tier == RepairTier::Tier2InProcessListener {
                    ep.tier2_attempted_in_episode = true;
                }
                ep.try_log.len() - 1
            };
            if let Err(e) = self.save_episodes(&episode_file, episode_max_bytes) {
                if let Some(ep) = self.store.episodes.get_mut(&id) {
                    ep.try_log.pop();
                    ep.tier2_attempted_in_episode = prev_tier2_flag;
                }
                held_reasons.insert(id, format!("refused: pre-act episode persist failed: {e}"));
                continue;
            }

            // Execute the repair!
            acted_this_pass = true;
            let repair_res = self.run_repair(spec, tier, settings, now);

            // Immediate follow-up live re-probe (Rule 5: ok-exit while post-probe stays RED counts as FAILED!).
            let mut post_units = PassUnitCache::default();
            let post_probe = self.probe_entry(spec, settings, now, &mut post_units);
            let effective_ok = repair_res.ok && post_probe.status == Status::Green;

            let after_row = json!({
                "phase": "after",
                "at": now,
                "incident": spec.id,
                "try": try_num,
                "max_tries": max_tries,
                "tier": tier,
                "repair_ok": repair_res.ok,
                "repair_detail": repair_res.detail,
                "post_status": post_probe.status,
                "post_detail": post_probe.detail,
                "effective_ok": effective_ok,
            });
            let _ = self.append_audit_row(&after_row);

            let finished_attempt = RepairAttempt {
                at: now,
                tier,
                what: format!("{:?}", tier),
                repair_ok: repair_res.ok,
                repair_detail: repair_res.detail.clone(),
                post_status: post_probe.status,
                post_detail: post_probe.detail.clone(),
                effective_ok,
            };

            let ep = self.store.episodes.entry(id.clone()).or_default();
            if let Some(slot) = ep.try_log.get_mut(attempt_idx) {
                *slot = finished_attempt;
            } else {
                ep.try_log.push(finished_attempt);
            }
            if tier == RepairTier::Tier2InProcessListener {
                ep.tier2_attempted_in_episode = true;
            }
            if effective_ok {
                ep.last_repaired_at = Some(now);
                ep.clear_episode();
            }
            self.last_status.insert(id.clone(), post_probe.status);
            self.last_probed_at.insert(id.clone(), now);
            self.cached_readings.insert(id.clone(), post_probe.clone());
            let reprobe_s = settings.int("incidents.reprobe_s").max(0) as f64;
            if reprobe_s > 0.0 {
                self.reprobe_due.insert(id.clone(), now + reprobe_s);
            }
            readings.insert(id, post_probe);
        }

        drop(hub_lock);

        if self.episodes_corrupt.is_none() {
            let _ = self.save_episodes(&episode_file, episode_max_bytes);
        }

        let rows: Vec<IncidentRowSnapshot> = specs
            .iter()
            .map(|spec| {
                let id = spec.id.to_string();
                let reading = readings.get(&id);
                let ep = self.store.episodes.get(&id);
                IncidentRowSnapshot {
                    id: id.clone(),
                    status: reading.map_or(Status::Unknown, |r| r.status),
                    detail: reading.map_or_else(|| "unread".into(), |r| r.detail.clone()),
                    owner: spec.owner,
                    repair_tier: spec.repair_tier,
                    tries_in_window: ep.map_or(0, |e| e.recent_tries(now).len()),
                    paged: ep.is_some_and(|e| e.paged),
                    held_reason: held_reasons.get(&id).cloned(),
                    last_probe_at: self.last_probed_at.get(&id).copied().unwrap_or(now),
                }
            })
            .collect();

        let snap = IncidentSnapshot {
            mounted: true,
            enabled,
            effects_enabled,
            mode: if effects_enabled { "active".into() } else { "report-only".into() },
            updated_at: now,
            pass_count: self.pass_count,
            ledger_error: self.episodes_corrupt.clone(),
            rows,
        };

        // Atomically publish `<global>/<incidents.status_file>`.
        let status_file = settings.text("incidents.status_file");
        let status_path = self
            .global
            .join(if status_file.trim().is_empty() { "incident-status.json" } else { &status_file });
        if let Ok(bytes) = serde_json::to_vec_pretty(&status_json(&snap)) {
            let _ = atomic_write_bytes(&status_path, &bytes);
        }

        snap
    }
}

pub fn status_json(snap: &IncidentSnapshot) -> Value {
    let retired: Vec<Value> = RETIRED_INCIDENTS
        .iter()
        .map(|(id, why)| json!({"id": id, "why": why}))
        .collect();
    json!({
        "mounted": snap.mounted,
        "enabled": snap.enabled,
        "effects_enabled": snap.effects_enabled,
        "mode": snap.mode,
        "updated_at": snap.updated_at,
        "pass_count": snap.pass_count,
        "ledger_error": snap.ledger_error,
        "rows": snap.rows,
        "retired": retired,
    })
}

/// Serve `fleet incidents [status] [--json]` from the live mounted snapshot (falling back to the
/// unmounted stub only when no resident watch is mounted or `incidents.enabled` is false).
pub fn serve_status(args: &[&str], enabled: bool, snapshot: Option<&IncidentSnapshot>) -> CommandOutput {
    if fleetd_infra::argv::asks_help(args) {
        return CommandOutput::ok(
            crate::incidents_dark::INCIDENTS_USAGE,
            json!({ "usage": crate::incidents_dark::INCIDENTS_USAGE }),
        );
    }
    let (verb, rest) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (*first, rest),
        _ => ("status", args),
    };
    if verb != "status" || rest.iter().any(|a| *a != "--json") {
        return crate::incidents_dark::serve_status(args, enabled);
    }
    if !enabled {
        return crate::incidents_dark::serve_status(args, false);
    }
    let Some(snap) = snapshot.filter(|s| s.mounted) else {
        return crate::incidents_dark::serve_status(args, true);
    };
    let doc = status_json(snap);
    if rest.contains(&"--json") {
        let line = serde_json::to_string(&doc).unwrap_or_else(|_| "{}".into());
        return CommandOutput::ok(line, doc);
    }
    let red = snap.rows.iter().filter(|r| r.status == Status::Red).count();
    let unk = snap.rows.iter().filter(|r| r.status == Status::Unknown).count();
    let planned = snap.rows.iter().filter(|r| r.status == Status::Planned).count();
    let mut lines = vec![format!(
        "fleet incidents: {} rows (mode {}, pass {}, {} RED, {} UNKNOWN, {} PLANNED)",
        snap.rows.len(),
        snap.mode,
        snap.pass_count,
        red,
        unk,
        planned
    )];
    if let Some(err) = &snap.ledger_error {
        lines.push(format!("  LEDGER ERROR: {err}"));
    }
    for r in &snap.rows {
        let held = r
            .held_reason
            .as_deref()
            .map(|h| format!(" [{h}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  {:<24} {:<8} {}{}",
            r.id,
            r.status.as_str(),
            r.detail,
            held
        ));
    }
    if let Some(retired) = doc.get("retired").and_then(Value::as_array).filter(|r| !r.is_empty()) {
        lines.push(format!("retired ({}):", retired.len()));
        for item in retired {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let why = item.get("why").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  {id:<24} RETIRED  {why}"));
        }
    }
    CommandOutput::ok(lines.join("\n"), doc)
}
