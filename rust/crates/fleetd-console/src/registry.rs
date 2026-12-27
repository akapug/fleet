//! The console page registry and route catalogs.
//!
//! One row in `PAGES` is the contract for HTML, fragment, SSE, and `?format=json`.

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
    /// The Rainbow Compact (crate::rainbow_compact): the constitution's page one — five lines, their
    /// guards and weekly fire counts from the friction census.
    RainbowCompact,
    /// The activity page (crate::activity_page::PAGE): the seat activity graph (agents and lanes, 48 h); not a PAGES row.
    Activity,
    DueTruth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Page {
    pub key: &'static str,
    pub path: &'static str,
    pub title: &'static str,
    /// What a person would type into Find for this page, beside its title.
    pub words: &'static str,
    pub state: &'static str,
    pub cli: &'static str,
    pub reader: &'static str,
    pub source: SourceKind,
    pub supports_stream: bool,
    pub parts: &'static [&'static str],
}

macro_rules! page {
    ("home", $t:literal, $w:literal, $s:literal, $c:literal, $r:literal, $src:expr) => {
        page!(@ "home", "/", $t, $w, $s, $c, $r, $src, false, &[])
    };
    ($k:literal, $t:literal, $w:literal, $s:literal, $c:literal, $r:literal, $src:expr) => {
        page!(@ $k, concat!("/", $k), $t, $w, $s, $c, $r, $src, false, &[])
    };
    ($k:literal, $t:literal, $w:literal, $s:literal, $c:literal, $r:literal, $src:expr, stream: $st:expr, parts: $p:expr) => {
        page!(@ $k, concat!("/", $k), $t, $w, $s, $c, $r, $src, $st, $p)
    };
    (@ $k:expr, $path:expr, $t:expr, $w:expr, $s:expr, $c:expr, $r:expr, $src:expr, $st:expr, $p:expr) => {
        Page { key: $k, path: $path, title: $t, words: $w, state: $s, cli: $c, reader: $r, source: $src, supports_stream: $st, parts: $p }
    };
}

/// The console pages. Which menu row holds each is crate::navplan::ROWS (the aliases redirect HTML requests to the
/// page that took them in, via [`served_page`]).
pub const PAGES: &[Page] = &[
    page!("home", "Home", "now today start overview", "stable", "see each page", "home_read", SourceKind::Aggregate),
    page!("on-you", "On you", "ask decide question approve waiting", "stable", "fleet decide list; fleet asks list --open", "onyou_read", SourceKind::DecisionQueue),
    page!("chat", "Chat", "message room talk", "stable", "fleet chat rooms; fleet chat read --room R --last N", "chat_read", SourceKind::ChatLog, stream: true, parts: &[]),
    page!("work", "Work", "task todo ticket", "stable", "fab task list --all-projects", "work_read", SourceKind::TaskFold),
    page!("burndown", "Burndown", "graph trend open problems", "stable", "fab task list --all-projects --json; fleetd tick burndown show", "console_burndown.burndown_read", SourceKind::Burndown),
    page!("morning-trend", "Morning trend", "mood satisfaction", "experimental", "this page with ?format=json", "console_morning_trend.morning_trend_read", SourceKind::MorningLog),
    page!("projects", "Projects", "repo team", "stable", "fleet projects list; fleet team KEY; fleet ship mode --project P --json; fab task health --all-projects", "console_fabric.projects_read", SourceKind::ProjectRegistry),
    page!("lanes", "Branches", "branch worktree", "stable", "fab work list --json; fab work map --json (in the project)", "console_fabric.lanes_read", SourceKind::LaneRegistry),
    page!("pulse", "Pulse", "mood feeling", "experimental", "fleet seat mood set <word> --rating 1-5; this page with ?format=json", "pulse_read", SourceKind::Pulse),
    page!("nodes", "Machines", "machine box computer cpu gpu", "stable", "fab capacity --json", "nodes_read", SourceKind::Nodes),
    page!("drives", "Drives", "disk storage space full", "stable", "fleet vitals collect --dry", "drives_read", SourceKind::Vitals),
    page!("settings", "Settings", "option password login key", "stable", "fleet settings get KEY", "settings_read", SourceKind::SettingsFold),
    page!("big-asks", "Big asks", "plan request", "experimental", "fleet plan --json", "bigasks_read", SourceKind::BigAsks),
    page!("actuators", "Switches", "automatic fix toggle", "stable", "fleet toggle [NAME [on|off|status]]; fleet actuators; fleet actuators sample", "actuators_read", SourceKind::Actuators),
    page!("whispers", "Whispers", "note hint reminder", "experimental", "this page with ?format=json", "whispers_read", SourceKind::Whispers),
    page!("slice", "Slice", "rule ruling", "experimental", "fleet seat learn slice", "slice_read", SourceKind::Slice),
    page!("health", "Health", "broken error down slow status", "stable", "fleet q board health; fleet pieces list; timer probe; socket ops chat.index, hook.stats, identity.stats; fronts' gauges from run/fleetd-rs.sock.handoff-stats.json, hooks-unanswered.jsonl and /proc", "health_read", SourceKind::Health),
    page!("seats", "Agents", "agent seat who", "stable", "fleet seat list --json", "seats_read", SourceKind::SeatRecords),
    page!("capacity", "Capacity", "money cost spend quota limit account", "stable", "fleet capacity board --json --all; fleet burn; fleet creds; fleet accounts", "capacity_read", SourceKind::Capacity),
    page!("sessions", "Sessions", "history transcript", "stable", "fleet sessions", "sessions_read", SourceKind::Sessions),
    page!("experts", "Experts", "advice ask", "stable", "fleet expert list; fleet expert who PATH|WORDS; fleet expert for-files PATH; fleet expert ask|open|rebuild TOPIC; fleet expert expire [--topic TOPIC] --apply", "console_experts.experts_read", SourceKind::Experts),
    page!("fire", "Fire", "urgent emergency stop", "experimental", "fleet fire list; fleet fire stops; fleet fire stop ID", "console_fire.fire_read", SourceKind::Fire),
    page!("features", "Features", "phone notification voice switch", "stable", "fleet pieces list; fleet tools", "features_read", SourceKind::Features),
    page!("configs", "Skills", "skill", "stable", "fleet skills; fleet skills dupes; fleet store counts; fleet pieces list", "console_configs.configs_read", SourceKind::Configs),
    page!("map", "Map", "search", "experimental", "fleet map --regions --json; fleet map WORDS --json; fleet map --trailhead PROJECT", "console_map.map_read", SourceKind::AgentMap),
    page!("sensors", "Seat sensors", "seat live", "experimental", "fleet q NAME; fab score; fab release follow status; fab job list; the seat's transcript; this page with ?format=json", "console_sensors.read", SourceKind::Sensors, stream: true, parts: &[]),
    page!("loop", "Loop", "cycle", "experimental", "fleet loop SEAT --json", "console_loop.loop_read", SourceKind::Loop),
    page!("trace", "Trace", "log event", "experimental", "fleet q trace --since 1h [--until T] [--seat S] [--json]", "console_trace.trace_read", SourceKind::Trace),
    page!("models", "Models", "model ai", "stable", "fleet settings get models.roles; fleet settings get models.assign; lab eval status --campaign NAME", "console_models.models_read", SourceKind::Models),
    page!("landed", "Landed", "merge commit release shipped", "stable", "fab ci --json (in the repo); fleet q main; fab gate canary status --json", "console_fabric.landed_read", SourceKind::Landed),
    page!("signing", "Signing", "signature proof verify", "stable", "fleet notary SHA; fleet notary status|digest SEAT; fleet chat transport status; fleet chat verify; fleet premise-check ID; fab records list", "console_signing.signing_read", SourceKind::Signing, stream: false, parts: &["receipts"]),
    page!("rainbow-compact", "Rainbow Compact", "friction constitution", "stable", "fleet friction --days 7 --json", "console_compact.read", SourceKind::RainbowCompact),
];

/// Legacy redirect-only URL aliases not listed in [`PAGES`] or the nav menu:
/// HTML GETs redirect (302): `/team` and `/roster` to `/seats`, `/quota` to `/capacity`, `/plan` to `/work?tab=take`
/// (crate::http `moved_to`), while `?format=json` still answers at the old address.
pub const ALIAS_PAGES: &[Page] = &[
    page!("team", "Team", "", "stable", "fleet seat list --json; fleet capacity board", "console_team.team_read", SourceKind::SeatRecords),
    page!("roster", "Agent roster", "", "stable", "fleet seat list --json; fleet beacons --json; fleet q seat-health; fleet seat fold status SEAT", "console_roster.roster_read", SourceKind::RosterRecords),
    page!("quota", "Quota", "", "stable", "fleet burn; fleet creds; fleet accounts", "quota_page_read", SourceKind::Quota),
    page!("plan", "Plan", "", "stable", "fleet plan --json", "plan_read", SourceKind::Plan),
];

/// Pages in no menu row that answer alongside [`PAGES`].
static UNLISTED: &[&Page] = &[
    &crate::activity_page::PAGE,
    &crate::due_truth::PAGE,
];

/// Every page the console can answer a GET with: a page is served by being in one of these lists, and no other way
/// (`Console::answer_page` finds it here).
pub fn served_pages() -> impl Iterator<Item = &'static Page> {
    PAGES.iter().chain(ALIAS_PAGES).chain(UNLISTED.iter().copied())
}

/// The served page of one key, an alias or a page in no menu among them.
pub fn served_page(key: &str) -> Option<&'static Page> {
    served_pages().find(|page| page.key == key)
}

pub fn page_by_key(key: &str) -> Option<&'static Page> {
    PAGES.iter().find(|page| page.key == key)
}

impl Page {
    /// The menu row that holds this page ([`crate::navplan::ROWS`]); empty for a page no menu lists.
    pub fn group(&self) -> &'static str {
        crate::navplan::row_of(self.key).map_or("", |row| row.label)
    }

    /// True when this page sits in the `Experimental` menu row or carries `"experimental"` state.
    pub fn is_experimental(&self) -> bool {
        self.group() == crate::navplan::EXPERIMENTAL || self.state == "experimental"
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
                    "group": p.group(),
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

/// The menu's rows ([`crate::navplan::ROWS`]) in order, each with its page keys, its own page first.
pub fn page_groups_json() -> serde_json::Value {
    serde_json::Value::Array(
        crate::navplan::ROWS
            .iter()
            .map(|row| {
                serde_json::json!({
                    "group": row.label,
                    "experimental": row.label == crate::navplan::EXPERIMENTAL,
                    "pages": row.pages().map(|p| p.key).collect::<Vec<_>>(),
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
pub(crate) const LAND_VETO_ROUTES: &[&str] = &["/api/owner/land/keep", "/api/owner/land/take-out"];

/// The 19 Owner Door GET `/api/*` endpoints (`ownerweb.py`, `ownerforms.py`, `ownerold.py`).
pub const KNOWN_GET_API_ENDPOINTS: &[&str] = &[
    "/api/decisions",
    "/api/owner/accounts",
    "/api/owner/break-glass",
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

/// The 56 unique Owner Door / console POST endpoints.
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
    "/api/owner/break-glass",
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
    "/api/owner/land/keep",
    "/api/owner/land/take-out",
    "/api/owner/launch",
    "/api/owner/meld/open",
    "/api/owner/models",
    "/api/owner/modules/loo",
    "/api/owner/modules/preset",
    "/api/owner/modules/switch",
    "/api/owner/node",
    "/api/owner/piece",
    "/api/owner/posture",
    "/api/owner/projects/state",
    "/api/owner/projects/team",
    "/api/owner/prune",
    "/api/owner/push",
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

/// The routes the console admits in place as shipped: `console.write_routes` in the settings catalog, the one list.
pub fn default_write_routes() -> &'static BTreeSet<String> {
    static ROUTES: std::sync::LazyLock<BTreeSet<String>> = std::sync::LazyLock::new(|| {
        let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        let list = catalog.default_of("console.write_routes").map(fleetd_store::settings::val::to_serde);
        list.as_ref().and_then(serde_json::Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect()
    });
    &ROUTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The console's built-in policy and the shipped setting are one list, and it names every write the pages draw a
    /// control for.
    #[test]
    fn the_shipped_write_routes_are_the_default_and_name_every_page_write() {
        let shipped = default_write_routes();
        assert_eq!(&crate::ConsoleSettings::default().write_routes, shipped);
        for route in [DECIDE_ROUTES, MODEL_ROUTES, CHAT_ROUTES, ACTUATOR_ROUTES, EXPERT_ROUTES, LAND_VETO_ROUTES].concat() {
            assert!(shipped.contains(route), "{route} is drawn by a page and not in console.write_routes as shipped");
        }
    }

    #[test]
    fn is_experimental_flags_group_or_state_and_rejects_stable_non_experimental() {
        let by_row = Page {
            key: "pulse",
            path: "/g",
            title: "G",
            words: "",
            state: "stable",
            cli: "",
            reader: "",
            source: SourceKind::Health,
            supports_stream: false,
            parts: &[],
        };
        let by_state = Page { key: "work", state: "experimental", ..by_row };
        let stable = Page { key: "work", ..by_row };
        let in_no_menu = Page { key: "due-truth", ..by_row };
        assert!(by_row.is_experimental());
        assert!(by_state.is_experimental());
        assert!(!stable.is_experimental());
        assert!(!in_no_menu.is_experimental() && in_no_menu.group().is_empty());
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
            assert_eq!(row["group"], page.group());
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
                page.group() == "Experimental",
                page.state == "experimental",
                "page {} mixes group {:?} and state {:?}",
                page.key,
                page.group(),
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
        assert_eq!(group_rows.len(), crate::navplan::ROWS.len());
        for (grow, row) in group_rows.iter().zip(crate::navplan::ROWS) {
            assert_eq!(grow["group"], row.label);
            assert_eq!(grow["experimental"], row.label == "Experimental");
        }
    }
}
