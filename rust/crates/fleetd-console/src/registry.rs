//! The console page registry and route catalogs.
//!
//! One row in `PAGES` is the contract for HTML, fragment, SSE, and `?format=json`.

use crate::settings::DEFAULT_WRITE_ROUTES;
use std::collections::BTreeSet;

/// The backing-shape family a page reads. The reader implementation is consolidated in
/// `backing`; adding a page is a registry row, not a copied parser.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceKind {
    Aggregate,
    DecisionQueue,
    ChatLog,
    TaskFold,
    Burndown,
    MorningLog,
    ProjectRegistry,
    LaneRegistry,
    SeatRecords,
    RosterRecords,
    Pulse,
    Nodes,
    Vitals,
    SettingsFold,
    BigAsks,
    Actuators,
    Plan,
    Whispers,
    Slice,
    Health,
    Utilization,
    Quota,
    Capacity,
    Sessions,
    Experts,
    Fire,
    Features,
    Configs,
    AgentMap,
    Sensors,
    Loop,
    Trace,
    Models,
    Landed,
    Signing,
    /// The progress board (crate::console_board::PAGE), served only while its host file exists; not a PAGES row.
    Progress,
    Activity,
    DueTruth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Page {
    pub key: &'static str,
    pub path: &'static str,
    pub title: &'static str,
    pub group: &'static str,
    pub state: &'static str,
    pub cli: &'static str,
    pub reader: &'static str,
    pub source: SourceKind,
    pub supports_stream: bool,
    pub parts: &'static [&'static str],
}

macro_rules! page {
    ("home", $t:literal, $g:literal, $s:literal, $c:literal, $r:literal, $src:expr) => {
        page!(@ "home", "/", $t, $g, $s, $c, $r, $src, false, &[])
    };
    ($k:literal, $t:literal, $g:literal, $s:literal, $c:literal, $r:literal, $src:expr) => {
        page!(@ $k, concat!("/", $k), $t, $g, $s, $c, $r, $src, false, &[])
    };
    ($k:literal, $t:literal, $g:literal, $s:literal, $c:literal, $r:literal, $src:expr, stream: $st:expr, parts: $p:expr) => {
        page!(@ $k, concat!("/", $k), $t, $g, $s, $c, $r, $src, $st, $p)
    };
    (@ $k:expr, $path:expr, $t:expr, $g:expr, $s:expr, $c:expr, $r:expr, $src:expr, $st:expr, $p:expr) => {
        Page { key: $k, path: $path, title: $t, group: $g, state: $s, cli: $c, reader: $r, source: $src, supports_stream: $st, parts: $p }
    };
}

/// The 34 console pages with one menu row per page (legacy `/team` and `/roster` aliases
/// redirect HTML requests to `/seats` via [`alias_page_by_key`]).
pub const PAGES: &[Page] = &[
    page!("home", "Home", "", "stable", "see each page", "home_read", SourceKind::Aggregate),
    page!("on-you", "On you", "", "stable", "fleet decide list; fleet asks list --open", "onyou_read", SourceKind::DecisionQueue),
    page!("chat", "Chat", "", "stable", "fleet chat rooms; fleet chat read --room R --last N", "chat_read", SourceKind::ChatLog, stream: true, parts: &[]),
    page!("work", "Work", "Work", "stable", "fab task list --all-projects", "work_read", SourceKind::TaskFold),
    page!("burndown", "Burndown", "Work", "stable", "fab task list --all-projects --json; fleetd tick burndown show", "console_burndown.burndown_read", SourceKind::Burndown),
    page!("morning-trend", "Morning trend", "Work", "stable", "this page with ?format=json", "console_morning_trend.morning_trend_read", SourceKind::MorningLog),
    page!("projects", "Projects", "Work", "stable", "fleet projects list; fleet team KEY; fleet ship mode --project P --json; fab task health --all-projects", "console_fabric.projects_read", SourceKind::ProjectRegistry),
    page!("lanes", "Lanes", "Work", "stable", "fab work list --json; fab work map --json (in the project)", "console_fabric.lanes_read", SourceKind::LaneRegistry),
    page!("pulse", "Pulse", "Experimental", "experimental", "fleet seat mood set <word> --rating 1-5; this page with ?format=json", "pulse_read", SourceKind::Pulse),
    page!("nodes", "Nodes", "Fleet", "stable", "fab capacity --json", "nodes_read", SourceKind::Nodes),
    page!("drives", "Drives", "Fleet", "stable", "fleet vitals collect --dry", "drives_read", SourceKind::Vitals),
    page!("settings", "Settings", "Config", "stable", "fleet settings get KEY", "settings_read", SourceKind::SettingsFold),
    page!("big-asks", "Big asks", "Experimental", "experimental", "fleet plan --json", "bigasks_read", SourceKind::BigAsks),
    page!("actuators", "Actuators & Digest", "Experimental", "experimental", "fleet toggle [NAME [on|off|status]]; fleet actuators; fleet actuators sample", "actuators_read", SourceKind::Actuators),
    page!("plan", "Plan", "Experimental", "experimental", "fleet plan --json", "plan_read", SourceKind::Plan),
    page!("whispers", "Whispers", "Experimental", "experimental", "this page with ?format=json", "whispers_read", SourceKind::Whispers),
    page!("slice", "Slice", "Experimental", "experimental", "fleet seat learn slice", "slice_read", SourceKind::Slice),
    page!("health", "Health", "Experimental", "experimental", "fleet pieces list; timer probe; socket ops chat.index, hook.stats, identity.stats; fronts' gauges from run/fleetd-rs.sock.handoff-stats.json, hooks-unanswered.jsonl and /proc", "health_read", SourceKind::Health),
    page!("seats", "Seats", "Fleet", "stable", "fleet seat list --json", "seats_read", SourceKind::SeatRecords),
    page!("utilization", "Utilization", "Fleet", "stable", "fleet capacity; fleet q width; fleet q idle-seat", "utilization_read", SourceKind::Utilization),
    page!("quota", "Quota", "Fleet", "stable", "fleet burn; fleet creds; fleet accounts", "quota_page_read", SourceKind::Quota),
    page!("capacity", "Capacity", "Fleet", "stable", "fleet capacity board --json --all", "capacity_read", SourceKind::Capacity),
    page!("sessions", "Sessions", "Fleet", "stable", "fleet sessions", "sessions_read", SourceKind::Sessions),
    page!("experts", "Experts", "Fleet", "stable", "fleet expert list; fleet expert for-files PATH; fleet expert ask|open|rebuild TOPIC; fleet expert expire [--topic TOPIC] --apply", "console_experts.experts_read", SourceKind::Experts),
    page!("fire", "Fire", "Experimental", "experimental", "fleet fire list; fleet fire why ID; fleet fire stop ID", "console_fire.fire_read", SourceKind::Fire),
    page!("features", "Features", "Config", "stable", "fleet pieces list; fleet tools", "features_read", SourceKind::Features),
    page!("configs", "Configs", "Config", "stable", "fleet skills; fleet skills dupes; fleet store counts; fleet pieces list", "console_configs.configs_read", SourceKind::Configs),
    page!("map", "Map", "Experimental", "experimental", "fleet map --regions --json; fleet map WORDS --json; fleet map --trailhead PROJECT", "console_map.map_read", SourceKind::AgentMap),
    page!("sensors", "Seat sensors", "Experimental", "experimental", "fleet q NAME; the seat's transcript; this page with ?format=json", "console_sensors.read", SourceKind::Sensors, stream: true, parts: &[]),
    page!("loop", "Loop", "Experimental", "experimental", "fleet loop SEAT --json", "console_loop.loop_read", SourceKind::Loop),
    page!("trace", "Trace", "Experimental", "experimental", "fleet q trace --since 1h [--until T] [--seat S] [--json]", "console_trace.trace_read", SourceKind::Trace),
    page!("models", "Models", "Config", "stable", "fleet settings get models.roles; fleet settings get models.assign; lab eval status --campaign NAME", "console_models.models_read", SourceKind::Models),
    page!("landed", "Landed", "History", "stable", "fab ci --json (in the repo); fab ci trunk; fab gate canary status --json", "console_fabric.landed_read", SourceKind::Landed),
    page!("signing", "Signing", "History", "stable", "fleet notary SHA; fleet notary status|digest SEAT; fleet chat transport status; fleet chat verify; fleet premise-check ID; fab records list", "console_signing.signing_read", SourceKind::Signing, stream: false, parts: &["receipts"]),
];

/// Legacy redirect-only URL aliases not listed in [`PAGES`] or the nav menu:
/// HTML GETs redirect (302) to `/seats` while `?format=json` continues to serve the unified seats payload.
pub const ALIAS_PAGES: &[Page] = &[
    page!("team", "Team", "Fleet", "stable", "fleet seat list --json; fleet capacity board", "console_team.team_read", SourceKind::SeatRecords),
    page!("roster", "Agent roster", "Fleet", "stable", "fleet seat list --json; fleet beacons --json; fleet q seat-health; fleet seat fold status SEAT", "console_roster.roster_read", SourceKind::RosterRecords),
];

pub fn page_by_key(key: &str) -> Option<&'static Page> {
    PAGES.iter().find(|page| page.key == key)
}

pub fn alias_page_by_key(key: &str) -> Option<&'static Page> {
    ALIAS_PAGES.iter().find(|page| page.key == key)
}

impl Page {
    /// True when this page sits in the `Experimental` nav group or carries `"experimental"` state.
    pub fn is_experimental(&self) -> bool {
        self.group == "Experimental" || self.state == "experimental"
    }
}

/// Every entry mirrors one row of [`PAGES`] in registry order with its route, title, nav group,
/// maturity state, and explicit `experimental` flag so the board and walkers read one source of
/// truth without scraping HTML.
pub fn pages_json() -> serde_json::Value {
    serde_json::Value::Array(
        PAGES
            .iter()
            .map(|p| {
                serde_json::json!({
                    "key": p.key,
                    "path": p.path,
                    "title": p.title,
                    "group": p.group,
                    "state": p.state,
                    "experimental": p.is_experimental(),
                    "cli": p.cli,
                    "supports_stream": p.supports_stream,
                    "parts": p.parts,
                })
            })
            .collect(),
    )
}

/// The console's nav groups in [`crate::navplan::GROUPS`] order with each group's page keys.
pub fn page_groups_json() -> serde_json::Value {
    serde_json::Value::Array(
        crate::navplan::GROUPS
            .iter()
            .map(|&group| {
                let members: Vec<&'static str> =
                    PAGES.iter().filter(|p| p.group == group).map(|p| p.key).collect();
                serde_json::json!({
                    "group": group,
                    "experimental": group == "Experimental",
                    "pages": members,
                })
            })
            .collect(),
    )
}

/// Page keys classified as Experimental in [`PAGES`] order (matches `pages` where `experimental == true`).
pub fn experimental_pages_json() -> serde_json::Value {
    serde_json::Value::Array(
        PAGES
            .iter()
            .filter(|p| p.is_experimental())
            .map(|p| serde_json::Value::String(p.key.to_owned()))
            .collect(),
    )
}

/// The routes admitted in-place by the console's default `console.write_routes`.
pub const CONSOLE_WRITE_ROUTES: &[&str] = DEFAULT_WRITE_ROUTES;

pub const DECIDE_ROUTES: &[&str] = &[
    "/api/decisions/verdict",
    "/api/decisions/comment",
    "/api/decisions/deliver",
    "/api/decisions/file",
    "/api/decisions/revise",
    "/api/decisions/withdraw",
    "/api/decisions/dismiss",
];
pub const MODEL_ROUTES: &[&str] = &["/api/owner/models"];
pub const CHAT_ROUTES: &[&str] = &[
    "/api/owner/chat",
    "/api/owner/chat/open",
    "/api/owner/chat/read",
    "/api/owner/dm",
    "/api/owner/meld/open",
    "/api/owner/react",
    "/api/owner/reply",
];
pub const ACTUATOR_ROUTES: &[&str] = &["/api/owner/toggle", "/api/owner/actuators"];
pub const EXPERT_ROUTES: &[&str] = &["/api/owner/experts"];

/// The 18 Owner Door GET `/api/*` endpoints (`ownerweb.py`, `ownerforms.py`, `ownerold.py`).
pub const KNOWN_GET_API_ENDPOINTS: &[&str] = &[
    "/api/decisions",
    "/api/owner/accounts",
    "/api/owner/burn/families",
    "/api/owner/capacity",
    "/api/owner/codex-reset",
    "/api/owner/config",
    "/api/owner/force-move",
    "/api/owner/friction/dial",
    "/api/owner/furlough",
    "/api/owner/homes",
    "/api/owner/modules/pieces",
    "/api/owner/piece",
    "/api/owner/posture",
    "/api/owner/reboot-plan",
    "/api/owner/skill",
    "/api/owner/store/review",
    "/api/owner/task/notes",
    "/api/owner/toggle",
];

/// The 53 unique Owner Door / console POST endpoints.
pub const KNOWN_POST_ENDPOINTS: &[&str] = &[
    "/api/decisions/comment",
    "/api/decisions/deliver",
    "/api/decisions/dismiss",
    "/api/decisions/file",
    "/api/decisions/revise",
    "/api/decisions/verdict",
    "/api/decisions/withdraw",
    "/api/owner/accounts",
    "/api/owner/actuators",
    "/api/owner/auth",
    "/api/owner/burn/declare",
    "/api/owner/capacity/set",
    "/api/owner/chat",
    "/api/owner/chat/open",
    "/api/owner/chat/read",
    "/api/owner/codex-reset",
    "/api/owner/config",
    "/api/owner/config/restore",
    "/api/owner/cwd",
    "/api/owner/dm",
    "/api/owner/experts",
    "/api/owner/force-move",
    "/api/owner/friction/dial",
    "/api/owner/furlough/recall",
    "/api/owner/handoff",
    "/api/owner/homes",
    "/api/owner/inject/act",
    "/api/owner/kudos",
    "/api/owner/launch",
    "/api/owner/meld/open",
    "/api/owner/models",
    "/api/owner/modules/loo",
    "/api/owner/modules/preset",
    "/api/owner/modules/switch",
    "/api/owner/piece",
    "/api/owner/posture",
    "/api/owner/projects/state",
    "/api/owner/projects/team",
    "/api/owner/prune",
    "/api/owner/react",
    "/api/owner/reboot-plan",
    "/api/owner/reply",
    "/api/owner/revoke",
    "/api/owner/seat",
    "/api/owner/seat/rename",
    "/api/owner/settings",
    "/api/owner/ship/mode",
    "/api/owner/signout",
    "/api/owner/skill",
    "/api/owner/store/confirm",
    "/api/owner/store/reject",
    "/api/owner/task/comment",
    "/api/owner/toggle",
];

pub fn default_write_routes() -> BTreeSet<String> {
    CONSOLE_WRITE_ROUTES.iter().map(|x| (*x).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn is_experimental_flags_group_or_state_and_rejects_stable_non_experimental() {
        let by_group = Page {
            key: "g",
            path: "/g",
            title: "G",
            group: "Experimental",
            state: "stable",
            cli: "",
            reader: "",
            source: SourceKind::Health,
            supports_stream: false,
            parts: &[],
        };
        let by_state = Page { group: "Work", state: "experimental", ..by_group };
        let stable = Page { group: "Work", state: "stable", ..by_group };
        let flat_stable = Page { group: "", state: "stable", ..by_group };
        assert!(by_group.is_experimental());
        assert!(by_state.is_experimental());
        assert!(!stable.is_experimental());
        assert!(!flat_stable.is_experimental());
    }

    #[test]
    fn pages_and_groups_json_partition_registry_deterministically() {
        let pages = pages_json();
        let rows = pages.as_array().expect("pages array");
        assert_eq!(rows.len(), PAGES.len());
        let groups = page_groups_json();
        let group_rows = groups.as_array().expect("page_groups array");
        let exp_keys = experimental_pages_json();
        let exp_list: Vec<&str> = exp_keys
            .as_array()
            .expect("experimental_pages array")
            .iter()
            .map(|v| v.as_str().expect("string key"))
            .collect();

        let mut seen = BTreeSet::new();
        for (row, page) in rows.iter().zip(PAGES.iter()) {
            assert!(seen.insert(page.key), "duplicate page key {}", page.key);
            assert_eq!(row["key"], page.key);
            assert_eq!(row["path"], page.path);
            assert_eq!(row["title"], page.title);
            assert_eq!(row["group"], page.group);
            assert_eq!(row["state"], page.state);
            assert_eq!(row["experimental"], page.is_experimental());
            assert_eq!(row["cli"], page.cli);
            assert_eq!(row["supports_stream"], page.supports_stream);
            let parts: Vec<&str> = row["parts"]
                .as_array()
                .expect("parts array")
                .iter()
                .map(|v| v.as_str().expect("part str"))
                .collect();
            assert_eq!(parts.as_slice(), page.parts);
            assert_eq!(
                page.group == "Experimental",
                page.state == "experimental",
                "page {} mixes group {:?} and state {:?}",
                page.key,
                page.group,
                page.state
            );
        }

        let exp_from_rows: Vec<&str> = rows
            .iter()
            .filter(|r| r["experimental"] == true)
            .map(|r| r["key"].as_str().unwrap())
            .collect();
        let non_exp_from_rows: Vec<&str> = rows
            .iter()
            .filter(|r| r["experimental"] == false)
            .map(|r| r["key"].as_str().unwrap())
            .collect();
        assert_eq!(exp_from_rows.len() + non_exp_from_rows.len(), PAGES.len());
        assert_eq!(exp_list, exp_from_rows);
        assert_eq!(group_rows.len(), crate::navplan::GROUPS.len());
        for (grow, &name) in group_rows.iter().zip(crate::navplan::GROUPS.iter()) {
            assert_eq!(grow["group"], name);
            assert_eq!(grow["experimental"], name == "Experimental");
        }
    }
}
