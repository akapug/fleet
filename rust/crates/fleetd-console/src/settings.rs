
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Default 20 in-place console write routes (`fleetd/defaults.d/console.json` `console.write_routes`).
pub const DEFAULT_WRITE_ROUTES: &[&str] = &[
    "/api/owner/chat",
    "/api/owner/chat/open",
    "/api/owner/chat/read",
    "/api/owner/dm",
    "/api/owner/meld/open",
    "/api/owner/react",
    "/api/owner/reply",
    "/api/owner/models",
    "/api/owner/toggle",
    "/api/owner/actuators",
    "/api/owner/voice/tts",
    "/api/owner/voice/stt",
    "/api/decisions/verdict",
    "/api/decisions/comment",
    "/api/decisions/deliver",
    "/api/decisions/file",
    "/api/decisions/revise",
    "/api/decisions/withdraw",
    "/api/decisions/dismiss",
    "/api/owner/experts",
];

/// Default chat reactions (`fleetd/defaults.d/console.json` `console.chat_reacts`).
pub const DEFAULT_CHAT_REACTS: &[&str] = &["👍", "🎉", "🔥", "❤️", "👀"];

pub const DEFAULT_GAUGE_PAGES: &[&str] = &["home", "chat", "health"];

/// Default console residents (`console.residents`). The unit that serves the owner's console.
pub const DEFAULT_RESIDENTS: &[&str] = &["fleet-fleetd-current"];

/// Default skill homes (`fleetd/defaults.d/console.json` `console.skill_homes`).
pub const DEFAULT_SKILL_HOMES: &[&str] = &["~/.claude/skills", "~/.claude-homes/*/skills"];

/// Default project skip dirs (`fleetd/defaults.d/console.json` `console.project_skip_dirs`).
pub const DEFAULT_PROJECT_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    ".cache",
    "vendor",
    ".worktrees",
    ".worktree",
];

/// Default burndown ratchet marks (`fleetd/defaults.d/console.json` `console.burndown_marks`).
pub const DEFAULT_BURNDOWN_MARKS: &[&str] = &["40", "30", "20", "10", "0"];

/// Default ledger projects (`console.ledger_projects`).
pub const DEFAULT_LEDGER_PROJECTS: &[&str] = &["fleet"];

/// Default read-only ledgers (`console.readonly_ledgers`).
pub const DEFAULT_READONLY_LEDGERS: &[&str] = &[];

/// Default owner mood stickers used by the owner door.
pub const DEFAULT_MOOD_STICKERS: &[&str] = &["star", "rocket", "bullseye", "fire", "heart"];

pub const DEFAULT_MEMO_KEPT_PREFIXES: &[&str] = &["chat:"];

/// Per-page weight and speed budgets (`fleetd/defaults.d/console.json` `console.page_budget_*`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PageBudgets {
    pub bytes: BTreeMap<String, usize>,
    pub script_bytes: BTreeMap<String, usize>,
    pub linked: BTreeMap<String, usize>,
    pub requests: BTreeMap<String, usize>,
    pub pollers: BTreeMap<String, usize>,
    pub p50_ms: BTreeMap<String, f64>,
    pub p95_ms: BTreeMap<String, f64>,
    pub cold_ms: BTreeMap<String, f64>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

fn owned<C: FromIterator<String>>(items: &[&str]) -> C {
    items.iter().copied().map(str::to_owned).collect()
}

fn btree<V: Copy>(pairs: &[(&str, V)]) -> BTreeMap<String, V> {
    pairs.iter().map(|&(k, v)| (k.to_owned(), v)).collect()
}

macro_rules! settings_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $(
                $(#[$fmeta:meta])*
                $field:ident : $ty:ty = $default:expr
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name {
            $(
                $(#[$fmeta])*
                pub $field: $ty,
            )*
            #[serde(default, flatten)]
            pub extra: Map<String, Value>,
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $($field: $default,)*
                    extra: Map::new(),
                }
            }
        }
    };
}

impl Default for PageBudgets {
    fn default() -> Self {
        Self {
            bytes: btree(&[
                ("*", 65_536), ("chat", 114_688), ("seats", 81_920), ("utilization", 131_072), ("features", 131_072),
                ("whispers", 524_288), ("sensors", 98_304), ("roster", 262_144),
            ]),
            script_bytes: btree(&[
                ("*", 3_072), ("home", 12_288), ("chat", 16_384), ("on-you", 8_192), ("models", 9_216),
                ("sensors", 4_608), ("signing", 4_096), ("experts", 6_144), ("actuators", 6_144),
            ]),
            linked: btree(&[("*", 0)]),
            requests: btree(&[("*", 1), ("signing", 2)]),
            pollers: btree(&[("*", 0)]),
            p50_ms: btree(&[("*", 100.0), ("signing", 300.0), ("features", 300.0)]),
            p95_ms: btree(&[("*", 250.0), ("signing", 600.0), ("features", 600.0)]),
            cold_ms: btree(&[("*", 1_000.0), ("signing", 2_000.0), ("quota", 2_000.0), ("team", 2_000.0), ("capacity", 2_000.0)]),
            extra: Map::new(),
        }
    }
}

impl PageBudgets {
    pub fn budget_usize(table: &BTreeMap<String, usize>, key: &str) -> Option<usize> {
        table.get(key).or_else(|| table.get("*")).copied()
    }

    pub fn budget_f64(table: &BTreeMap<String, f64>, key: &str) -> Option<f64> {
        table.get(key).or_else(|| table.get("*")).copied()
    }
}

settings_struct! {
    /// Complete settings for the console surface (`fleetd/defaults.d/console.json`).
    pub struct ConsoleSettings {
        enabled: bool = true,
        bind_host: String = "127.0.0.1".into(),
        host_name: String = default_host_name(),
        lan_name: String = String::new(),
        canonical_host: String = "127.0.0.1".into(),
        port: u16 = 7433,
        default_port: u16 = 7433,
        tailnet_bind: String = String::new(),
        tailnet_peers: BTreeSet<IpAddr> = BTreeSet::new(),
        tailnet_retry_s: u64 = 30,
        tls: bool = false,
        /// The PEM certificate chain the TLS listener serves, read when `tls` is on.
        tls_cert: String = String::new(),
        /// The PEM private key matching `tls_cert`, read when `tls` is on.
        tls_key: String = String::new(),
        /// The explicit unprivileged port the tailnet TLS door serves (settled design: 7443). Host and
        /// Origin on that door must carry exactly this port. `0` admits nothing.
        tls_port: u16 = 7443,
        window_ttl_s: u64 = 43_200,
        window_request_s: u64 = 120,
        write_routes: BTreeSet<String> = owned(DEFAULT_WRITE_ROUTES),
        chat_reacts: Vec<String> = owned(DEFAULT_CHAT_REACTS),
        notice: String = String::new(),
        timezone: String = String::new(),
        old_url: String = "http://127.0.0.1:7433/".into(),
        residents: Vec<String> = owned(DEFAULT_RESIDENTS),
        user_mode: String = "vibecoder".into(),
        render_worker: String = "off".into(),
        render_timeout_s: f64 = 2.0,
        max_connections: usize = 32,
        max_header_bytes: usize = 8_192,
        max_request_bytes: usize = 8_192,
        request_timeout_s: f64 = 5.0,
        read_timeout_s: f64 = 35.0,
        refresh_s: u64 = 15,
        workers: usize = 4,
        fill_workers: usize = 2,
        warm_on_start: bool = true,
        stream_page_slots: usize = 4,
        stream_hold_s: u64 = 300,
        stream_retry_ms: u64 = 5_000,
        stream_poll_ms: u64 = 50,
        timings_window: usize = 256,
        page_start_grace_s: f64 = 60.0,
        page_window_s: f64 = 1_800.0,
        gauge_every_s: f64 = 30.0,
        gauge_pages: Vec<String> = owned(DEFAULT_GAUGE_PAGES),
        gauge_timeout_s: f64 = 10.0,
        gauge_refresh_after_s: f64 = 600.0,
        max_memo_entries: usize = 256,
        memo_max_bytes: usize = 134_217_728,
        json_cache_max_bytes: usize = 67_108_864,
        memo_kept_prefixes: Vec<String> = owned(DEFAULT_MEMO_KEPT_PREFIXES),
        column_id_ch: usize = 18,
        column_seat_ch: usize = 16,
        column_project_ch: usize = 20,
        table_stack_px: usize = 760,
        compact_fact_chars: usize = 160,
        room_slug_max_chars: usize = 128,
        default_chat_room: String = "fleet-main".into(),
        chat_rooms_shown: usize = 30,
        chat_rows_shown: usize = 40,
        chat_presence_s: u64 = 900,
        chat_quiet_days: f64 = 1.0,
        chat_unread_cap: usize = 200,
        chat_unread_ttl_s: f64 = 30.0,
        chat_ttl_s: f64 = 10.0,
        answers_shown: usize = 8,
        seats_ttl_s: f64 = 30.0,
        quota_ttl_s: f64 = 60.0,
        timers_ttl_s: f64 = 60.0,
        vitals_ttl_s: f64 = 60.0,
        fabd_client_root: String = String::new(),
        fabd_timeout_s: f64 = 30.0,
        fabd_ttl_s: f64 = 15.0,
        utilization_read_bytes: usize = 33_554_432,
        utilization_ttl_s: u64 = 30,
        friction_days: u64 = 7,
        friction_top: usize = 5,
        slice_turns_shown: usize = 20,
        skill_homes: Vec<String> = owned(DEFAULT_SKILL_HOMES),
        project_roots: Vec<String> = Vec::new(),
        project_skip_dirs: Vec<String> = owned(DEFAULT_PROJECT_SKIP_DIRS),
        usage_history_hours: u64 = 168,
        usage_history_max_bytes: usize = 33_554_432,
        usage_history_path: String = "~/.cache/fleet/native-usage-history.jsonl".into(),
        /// `console.node_history_dir`: where example-project's node-history writes history.json and history.html (/node-history).
        node_history_dir: String = "~/.cache/pack-vitals".into(),
        node_history_max_bytes: usize = 67_108_864,
        storage_max_bytes: usize = 1_048_576,
        sessions_shown: usize = 60,
        sessions_all: usize = 20_000,
        tray_max: usize = 12,
        sessions_ttl_s: f64 = 60.0,
        sessions_timeout_s: f64 = 120.0,
        roster_rows_shown: usize = 200,
        work_rows_shown: usize = 40,
        work_ttl_s: f64 = 60.0,
        burndown_days: u64 = 14,
        burndown_hours: u64 = 72,
        burndown_marks: Vec<String> = owned(DEFAULT_BURNDOWN_MARKS),
        morning_trend_file: String = "{global}/.state/morning-trend.jsonl".into(),
        lands_shown: usize = 60,
        keeper_stale_days: u64 = 7,
        evals_shown: usize = 30,
        models_ttl_s: f64 = 60.0,
        lands_ttl_s: f64 = 60.0,
        lanes_ttl_s: f64 = 300.0,
        projects_ttl_s: f64 = 60.0,
        signing_rows_shown: usize = 30,
        signing_ttl_s: f64 = 30.0,
        signing_seats_ttl_s: f64 = 300.0,
        events_tail_bytes: usize = 262_144,
        plan_ttl_s: f64 = 60.0,
        old_verb_ttl_s: u64 = 300,
        old_verb_timeout_s: u64 = 120,
        settings_rows_shown: usize = 100,
        whispers_turns_shown: usize = 40,
        whispers_window_h: u64 = 24,
        map_ttl_s: f64 = 60.0,
        map_search_s: f64 = 5.0,
        loop_ttl_s: f64 = 30.0,
        ledger_projects: Vec<String> = owned(DEFAULT_LEDGER_PROJECTS),
        readonly_ledgers: Vec<String> = owned(DEFAULT_READONLY_LEDGERS),
        rollup_memory_max_gb: usize = 4,
        max_json_document_bytes: usize = 1_048_576,
        /// `console.decisions_read_bytes`: the owner-decision and owner-ask ledgers read whole up to this, else UNKNOWN.
        decisions_read_bytes: usize = 4_194_304,
        /// `console.owner_ask_label`: the label that marks a task row as one of the owner's asks, read from the records.
        /// The code holds no owner's name: this installation sets it to its own label in its config.
        owner_ask_label: String = "owner-ask".into(),
        /// `console.owner_wait_phrases`: the words in a task row's next step, note or last clock move that say the owner must act
        /// (`{owner}` is his name). A row that says one reads "waiting on you" on /on-you and sorts first.
        owner_wait_phrases: Vec<String> = owned(fleetd_infra::owner_wait::DEFAULT_PHRASES),
        /// `clock.zone`: the owner's clock, an IANA zone name (zoneinfo). Owner-facing times render in it, so the owner
        /// never does UTC math. The same key the morning report, the burn reset clock and the intent log read.
        clock_zone: String = "America/Los_Angeles".into(),
        max_log_read_bytes: usize = 262_144,
        max_log_rows: usize = 200,
        max_directory_records: usize = 500,
        health_hook_p95_ms: f64 = 100.0,
        health_unanswered_max: u64 = 0,
        budgets: PageBudgets = PageBudgets::default(),
    }
}

/// `console.host_name`'s default, `fleet-{hostname}.localhost`, expanded with this machine's short host name.
pub fn default_host_name() -> String {
    crate::listen::expand_name(crate::listen::DEFAULT_HOST_NAME, &crate::listen::machine_short_hostname())
}

/// A name setting's value expanded: `{hostname}` is this machine's short host name.
fn expanded(template: &str) -> String {
    crate::listen::expand_name(template, &crate::listen::machine_short_hostname())
}

fn canonical_of(host_name: &str, loopback: &str) -> String {
    if host_name.is_empty() {
        loopback.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase()
    } else {
        host_name.to_owned()
    }
}

fn parse_tailnet_peer(value: &Value) -> Option<IpAddr> {
    value.as_str()?.trim().trim_start_matches('[').trim_end_matches(']').parse().ok()
}

fn is_ipv6_loopback(s: &str) -> bool {
    matches!(s, "::1" | "[::1]" | "::")
}

fn nonempty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn ov_bool(map: &Map<String, Value>, key: &str, dst: &mut bool) {
    if let Some(v) = map.get(key).and_then(Value::as_bool) { *dst = v; }
}

fn ov_u16(map: &Map<String, Value>, key: &str, dst: &mut u16) {
    if let Some(v) = map.get(key).and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()) { *dst = v; }
}

fn ov_u16_between(map: &Map<String, Value>, key: &str, min: u16, max: u16, dst: &mut u16) {
    if let Some(v) = map.get(key).and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()).filter(|n| (min..=max).contains(n)) {
        *dst = v;
    }
}

fn ov_usize_min(map: &Map<String, Value>, key: &str, min: u64, dst: &mut usize) {
    if let Some(v) = map.get(key).and_then(Value::as_u64).filter(|&n| n >= min) {
        *dst = usize::try_from(v).unwrap_or(usize::MAX);
    }
}

fn ov_f64_max(map: &Map<String, Value>, key: &str, max: f64, dst: &mut f64) {
    if let Some(v) = map.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && (0.0..=max).contains(n)) {
        *dst = v;
    }
}

fn ov_u64_between(map: &Map<String, Value>, key: &str, min: u64, max: u64, dst: &mut u64) {
    if let Some(v) = map.get(key).and_then(Value::as_u64).filter(|n| (min..=max).contains(n)) {
        *dst = v;
    }
}

fn ov_usize_between(map: &Map<String, Value>, key: &str, min: u64, max: u64, dst: &mut usize) {
    if let Some(v) = map.get(key).and_then(Value::as_u64).filter(|n| (min..=max).contains(n)) {
        if let Ok(n) = usize::try_from(v) {
            *dst = n;
        }
    }
}

fn ov_f64_between(map: &Map<String, Value>, key: &str, min: f64, max: f64, dst: &mut f64) {
    if let Some(v) = map.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && (min..=max).contains(n)) {
        *dst = v;
    }
}

fn ov_text(map: &Map<String, Value>, key: &str, dst: &mut String) {
    if let Some(v) = map.get(key).and_then(Value::as_str) {
        *dst = v.to_owned();
    }
}

fn ov_words(map: &Map<String, Value>, key: &str, dst: &mut Vec<String>) {
    let Some(arr) = map.get(key).and_then(Value::as_array) else { return };
    if arr.iter().all(|v| v.as_str().is_some()) {
        *dst = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
    }
}

fn ov_choice(map: &Map<String, Value>, key: &str, choices: &[&str], dst: &mut String) {
    if let Some(v) = map.get(key).and_then(Value::as_str).filter(|v| choices.contains(v)) {
        *dst = v.to_owned();
    }
}

fn ov_ranks_usize(map: &Map<String, Value>, key: &str, dst: &mut BTreeMap<String, usize>) {
    let Some(obj) = map.get(key).and_then(Value::as_object) else { return };
    for (name, value) in obj {
        if let Some(n) = value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            dst.insert(name.clone(), n);
        }
    }
}

fn ov_ranks_f64(map: &Map<String, Value>, key: &str, dst: &mut BTreeMap<String, f64>) {
    let Some(obj) = map.get(key).and_then(Value::as_object) else { return };
    for (name, value) in obj {
        if let Some(n) = value.as_f64().filter(|n| n.is_finite() && *n >= 0.0) {
            dst.insert(name.clone(), n);
        }
    }
}

impl ConsoleSettings {
    pub fn canonical_name(&self) -> String {
        canonical_of(&self.host_name, &self.canonical_host)
    }

    /// The console's own address, as printed and linked: `http://<canonical name>:<port>/`.
    pub fn url(&self) -> String {
        format!("http://{}:{}/", crate::listen::host_printable(&self.canonical_name()), self.port)
    }

    /// Refuse a `console.host_name` that is not a `.localhost` name (only loopback may answer it) and a
    /// `console.lan_name` that is not a `.local` name. An empty name is off and always valid.
    pub fn validate_names(&self) -> Result<(), String> {
        if !self.host_name.is_empty() {
            crate::listen::validate_name("console.host_name", &self.host_name, crate::listen::HOST_NAME_SUFFIX)?;
        }
        if !self.lan_name.is_empty() {
            crate::listen::validate_name("console.lan_name", &self.lan_name, crate::listen::LAN_NAME_SUFFIX)?;
        }
        Ok(())
    }

    pub fn refuse_bad_names(&mut self) -> Vec<String> {
        let mut refused = Vec::new();
        if !self.host_name.is_empty() {
            if let Err(e) =
                crate::listen::validate_name("console.host_name", &self.host_name, crate::listen::HOST_NAME_SUFFIX)
            {
                refused.push(e);
                self.host_name.clear();
            }
        }
        if !self.lan_name.is_empty() {
            if let Err(e) =
                crate::listen::validate_name("console.lan_name", &self.lan_name, crate::listen::LAN_NAME_SUFFIX)
            {
                refused.push(e);
                self.lan_name.clear();
            }
        }
        refused
    }

    /// Check the raw optional Tailnet settings after applying the overlay. The ordinary
    /// overlay can discard malformed values; listener admission must refuse the whole set.
    pub fn validate_tailnet_overrides(&self, map: &Map<String, Value>) -> Result<(), String> {
        if map.get("console.tailnet_bind").is_some_and(|v| !v.is_string()) {
            return Err("console.tailnet_bind must be a string".into());
        }
        if self.tailnet_bind.trim().is_empty() {
            return Ok(());
        }
        if let Some(raw) = map.get("console.tailnet_peers") {
            let peers = raw.as_array().ok_or("console.tailnet_peers must be an array")?;
            if let Some(index) = peers.iter().position(|peer| parse_tailnet_peer(peer).is_none()) {
                return Err(format!("console.tailnet_peers[{index}] is not an IP address"));
            }
        }
        crate::listen::validate_tailnet_door(&self.tailnet_bind, &self.tailnet_peers).map(|_| ())
    }

    pub fn request_timeout(&self) -> Duration { fleetd_infra::time::safe_duration_secs(self.request_timeout_s.max(0.1)) }
    pub fn read_timeout(&self) -> Duration { fleetd_infra::time::safe_duration_secs(self.read_timeout_s.max(0.1)) }
    pub fn max_streams(&self) -> usize { self.max_connections.saturating_sub(self.stream_page_slots).max(1) }

    pub fn page_ttl_s(&self, key: &str) -> f64 {
        match key {
            "home" => self.refresh_s as f64,
            "chat" => self.chat_ttl_s,
            "seats" | "team" | "roster" | "capacity" => self.seats_ttl_s,
            "quota" => self.quota_ttl_s,
            "drives" => self.vitals_ttl_s,
            "nodes" => self.fabd_ttl_s,
            "utilization" => self.utilization_ttl_s as f64,
            "sessions" => self.sessions_ttl_s,
            "work" => self.work_ttl_s,
            "models" => self.models_ttl_s,
            "landed" => self.lands_ttl_s,
            "lanes" => self.lanes_ttl_s,
            "projects" => self.projects_ttl_s,
            "signing" => self.signing_ttl_s,
            "plan" | "big-asks" => self.plan_ttl_s,
            "map" => self.map_ttl_s,
            "loop" | "trace" => self.loop_ttl_s,
            "whispers" | "sensors" | "progress" | "activity" | "pulse" => self.refresh_s as f64,
            k if k == crate::console_board::ALIAS_PAGE.key => self.refresh_s as f64,
            _ => 0.0,
        }
    }

    pub fn effective_ttl_s(&self, key: &str, gauge: bool) -> f64 {
        let ttl = self.page_ttl_s(key);
        if gauge && ttl > 0.0 && self.gauge_refresh_after_s > 0.0 { ttl.max(self.gauge_refresh_after_s) } else { ttl }
    }

    /// Overlay `web.bind` and `console.*` keys from a flat settings map (e.g. `<global>/settings.json`).
    pub fn apply_overrides(&mut self, map: &Map<String, Value>) {
        ov_bool(map, "console.enabled", &mut self.enabled);
        if let Some(v) = nonempty_str(map, "web.bind") {
            self.bind_host = v.to_owned();
            self.canonical_host = if is_ipv6_loopback(v) {
                "::1".into()
            } else if crate::listen::is_loopback_name(v) || v == "0.0.0.0" {
                "127.0.0.1".into()
            } else {
                v.to_owned()
            };
        } else if let Some(v) = nonempty_str(map, "console.bind_host") {
            self.bind_host = v.to_owned();
        }
        if let Some(v) = map.get("console.host_name").and_then(Value::as_str) {
            self.host_name = expanded(v);
        }
        if let Some(v) = map.get("console.lan_name").and_then(Value::as_str) {
            self.lan_name = expanded(v);
        }
        if let Some(v) = map.get("console.canonical_host").and_then(Value::as_str) { self.canonical_host = v.to_owned(); }
        ov_u16(map, "console.port", &mut self.port);
        if let Some(v) = map.get("console.tailnet_bind").and_then(Value::as_str) { self.tailnet_bind = v.trim().to_owned(); }
        if let Some(arr) = map.get("console.tailnet_peers").and_then(Value::as_array) {
            self.tailnet_peers = arr.iter().filter_map(parse_tailnet_peer).collect();
        }
        ov_bool(map, "console.tls", &mut self.tls);
        if let Some(v) = map.get("console.tls_cert").and_then(Value::as_str) { self.tls_cert = v.trim().to_owned(); }
        if let Some(v) = map.get("console.tls_key").and_then(Value::as_str) { self.tls_key = v.trim().to_owned(); }
        ov_u16(map, "console.tls_port", &mut self.tls_port);
        if let Some(arr) = map.get("console.write_routes").and_then(Value::as_array) {
            self.write_routes = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        }
        if let Some(v) = map.get("console.health_hook_p95_ms").and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0) {
            self.health_hook_p95_ms = v;
        }
        if let Some(v) = map.get("console.health_unanswered_max").and_then(Value::as_u64) { self.health_unanswered_max = v; }
        ov_bool(map, "console.warm_on_start", &mut self.warm_on_start);
        ov_usize_min(map, "console.decisions_read_bytes", 1024, &mut self.decisions_read_bytes);
        ov_usize_min(map, "console.max_memo_entries", 1, &mut self.max_memo_entries);
        ov_usize_min(map, "console.json_cache_max_bytes", 1024, &mut self.json_cache_max_bytes);
        ov_f64_max(map, "console.gauge_refresh_after_s", 86_400.0, &mut self.gauge_refresh_after_s);
        ov_f64_max(map, "console.page_window_s", 604_800.0, &mut self.page_window_s);
        ov_f64_max(map, "console.page_start_grace_s", 3_600.0, &mut self.page_start_grace_s);

        // The catalog keys the struct already holds. A value outside the catalog's bounds keeps the default.
        ov_usize_between(map, "console.answers_shown", 1, 200, &mut self.answers_shown);
        ov_u64_between(map, "console.burndown_days", 1, 365, &mut self.burndown_days);
        ov_u64_between(map, "console.burndown_hours", 1, 720, &mut self.burndown_hours);
        ov_words(map, "console.burndown_marks", &mut self.burndown_marks);
        ov_u64_between(map, "console.chat_presence_s", 30, 86_400, &mut self.chat_presence_s);
        ov_f64_between(map, "console.chat_quiet_days", 0.0, 365.0, &mut self.chat_quiet_days);
        ov_words(map, "console.chat_reacts", &mut self.chat_reacts);
        ov_usize_between(map, "console.chat_rooms_shown", 1, 10_000, &mut self.chat_rooms_shown);
        ov_usize_between(map, "console.chat_rows_shown", 1, 1_000, &mut self.chat_rows_shown);
        ov_f64_between(map, "console.chat_ttl_s", 0.0, 3_600.0, &mut self.chat_ttl_s);
        ov_usize_between(map, "console.chat_unread_cap", 1, 100_000, &mut self.chat_unread_cap);
        ov_f64_between(map, "console.chat_unread_ttl_s", 0.0, 3_600.0, &mut self.chat_unread_ttl_s);
        ov_usize_between(map, "console.column_id_ch", 4, 80, &mut self.column_id_ch);
        ov_usize_between(map, "console.column_project_ch", 4, 80, &mut self.column_project_ch);
        ov_usize_between(map, "console.column_seat_ch", 4, 80, &mut self.column_seat_ch);
        ov_usize_between(map, "console.evals_shown", 1, 5_000, &mut self.evals_shown);
        ov_usize_between(map, "console.events_tail_bytes", 4_096, 16_777_216, &mut self.events_tail_bytes);
        ov_text(map, "console.fabd_client_root", &mut self.fabd_client_root);
        ov_f64_between(map, "console.fabd_timeout_s", 0.1, 60.0, &mut self.fabd_timeout_s);
        ov_f64_between(map, "console.fabd_ttl_s", 0.0, 3_600.0, &mut self.fabd_ttl_s);
        ov_usize_between(map, "console.fill_workers", 1, 64, &mut self.fill_workers);
        ov_u64_between(map, "console.friction_days", 1, 28, &mut self.friction_days);
        ov_usize_between(map, "console.friction_top", 1, 100, &mut self.friction_top);
        ov_f64_between(map, "console.gauge_every_s", 0.0, 3_600.0, &mut self.gauge_every_s);
        ov_words(map, "console.gauge_pages", &mut self.gauge_pages);
        ov_f64_between(map, "console.gauge_timeout_s", 1.0, 120.0, &mut self.gauge_timeout_s);
        ov_u64_between(map, "console.keeper_stale_days", 1, 365, &mut self.keeper_stale_days);
        ov_usize_between(map, "console.lands_shown", 1, 5_000, &mut self.lands_shown);
        ov_f64_between(map, "console.lands_ttl_s", 0.0, 3_600.0, &mut self.lands_ttl_s);
        ov_f64_between(map, "console.lanes_ttl_s", 0.0, 3_600.0, &mut self.lanes_ttl_s);
        ov_words(map, "console.ledger_projects", &mut self.ledger_projects);
        ov_f64_between(map, "console.loop_ttl_s", 0.0, 3_600.0, &mut self.loop_ttl_s);
        ov_f64_between(map, "console.map_search_s", 0.2, 60.0, &mut self.map_search_s);
        ov_f64_between(map, "console.map_ttl_s", 0.0, 3_600.0, &mut self.map_ttl_s);
        ov_usize_between(map, "console.max_connections", 1, 4_096, &mut self.max_connections);
        ov_usize_between(map, "console.max_request_bytes", 1_024, 1_048_576, &mut self.max_request_bytes);
        ov_usize_between(map, "console.memo_max_bytes", 1_048_576, 17_179_869_184, &mut self.memo_max_bytes);
        ov_f64_between(map, "console.models_ttl_s", 0.0, 3_600.0, &mut self.models_ttl_s);
        ov_text(map, "console.morning_trend_file", &mut self.morning_trend_file);
        ov_text(map, "console.notice", &mut self.notice);
        if let Some(v) = nonempty_str(map, "console.timezone").or_else(|| nonempty_str(map, "fabd_node.reboot_window_tz")) {
            self.timezone = v.to_owned();
        }
        ov_text(map, "console.owner_ask_label", &mut self.owner_ask_label);
        ov_words(map, "console.owner_wait_phrases", &mut self.owner_wait_phrases);
        // `clock.zone` is the owner's clock for every owner-facing time (the morning report, the burn clock, the intent
        // log all read it). The console reads the same key so its times are in the owner's zone, not UTC.
        if let Some(v) = nonempty_str(map, "clock.zone") { self.clock_zone = v.to_owned(); }
        ov_text(map, "console.old_url", &mut self.old_url);
        ov_u64_between(map, "console.old_verb_timeout_s", 1, 600, &mut self.old_verb_timeout_s);
        ov_u64_between(map, "console.old_verb_ttl_s", 0, 86_400, &mut self.old_verb_ttl_s);
        ov_ranks_usize(map, "console.page_budget_bytes", &mut self.budgets.bytes);
        ov_ranks_f64(map, "console.page_budget_cold_ms", &mut self.budgets.cold_ms);
        ov_ranks_usize(map, "console.page_budget_linked", &mut self.budgets.linked);
        ov_ranks_f64(map, "console.page_budget_p50_ms", &mut self.budgets.p50_ms);
        ov_ranks_f64(map, "console.page_budget_p95_ms", &mut self.budgets.p95_ms);
        ov_ranks_usize(map, "console.page_budget_pollers", &mut self.budgets.pollers);
        ov_ranks_usize(map, "console.page_budget_requests", &mut self.budgets.requests);
        ov_ranks_usize(map, "console.page_budget_script_bytes", &mut self.budgets.script_bytes);
        ov_f64_between(map, "console.plan_ttl_s", 0.0, 3_600.0, &mut self.plan_ttl_s);
        ov_words(map, "console.project_roots", &mut self.project_roots);
        ov_words(map, "console.project_skip_dirs", &mut self.project_skip_dirs);
        ov_f64_between(map, "console.projects_ttl_s", 0.0, 3_600.0, &mut self.projects_ttl_s);
        ov_f64_between(map, "console.quota_ttl_s", 0.0, 3_600.0, &mut self.quota_ttl_s);
        ov_f64_between(map, "console.read_timeout_s", 0.1, 300.0, &mut self.read_timeout_s);
        ov_words(map, "console.readonly_ledgers", &mut self.readonly_ledgers);
        ov_u64_between(map, "console.refresh_s", 0, 3_600, &mut self.refresh_s);
        ov_f64_between(map, "console.render_timeout_s", 0.05, 30.0, &mut self.render_timeout_s);
        ov_choice(map, "console.render_worker", &["off", "shadow", "on"], &mut self.render_worker);
        ov_f64_between(map, "console.request_timeout_s", 0.1, 300.0, &mut self.request_timeout_s);
        ov_words(map, "console.residents", &mut self.residents);
        ov_usize_between(map, "console.rollup_memory_max_gb", 1, 64, &mut self.rollup_memory_max_gb);
        ov_usize_between(map, "console.roster_rows_shown", 1, 5_000, &mut self.roster_rows_shown);
        ov_f64_between(map, "console.seats_ttl_s", 0.0, 3_600.0, &mut self.seats_ttl_s);
        ov_f64_between(map, "console.sessions_timeout_s", 1.0, 600.0, &mut self.sessions_timeout_s);
        ov_f64_between(map, "console.sessions_ttl_s", 0.0, 3_600.0, &mut self.sessions_ttl_s);
        ov_usize_between(map, "console.settings_rows_shown", 1, 10_000, &mut self.settings_rows_shown);
        ov_usize_between(map, "console.signing_rows_shown", 1, 1_000, &mut self.signing_rows_shown);
        ov_f64_between(map, "console.signing_seats_ttl_s", 0.0, 3_600.0, &mut self.signing_seats_ttl_s);
        ov_f64_between(map, "console.signing_ttl_s", 0.0, 3_600.0, &mut self.signing_ttl_s);
        ov_usize_between(map, "console.slice_turns_shown", 1, 500, &mut self.slice_turns_shown);
        ov_usize_between(map, "console.storage_max_bytes", 1_024, 16_777_216, &mut self.storage_max_bytes);
        ov_usize_between(map, "console.table_stack_px", 320, 2_000, &mut self.table_stack_px);
        ov_u64_between(map, "console.window_ttl_s", 1, 86_400, &mut self.window_ttl_s);
        ov_u64_between(map, "console.window_request_s", 1, 600, &mut self.window_request_s);
        ov_u64_between(map, "console.tailnet_retry_s", 1, 3_600, &mut self.tailnet_retry_s);
        ov_f64_between(map, "console.timers_ttl_s", 5.0, 3_600.0, &mut self.timers_ttl_s);
        ov_usize_between(map, "console.tray_max", 1, 64, &mut self.tray_max);
        ov_u64_between(map, "console.usage_history_hours", 1, 720, &mut self.usage_history_hours);
        ov_usize_between(map, "console.usage_history_max_bytes", 65_536, 268_435_456, &mut self.usage_history_max_bytes);
        ov_text(map, "console.usage_history_path", &mut self.usage_history_path);
        ov_usize_between(map, "console.utilization_read_bytes", 65_536, 1_073_741_824, &mut self.utilization_read_bytes);
        ov_u64_between(map, "console.utilization_ttl_s", 1, 3_600, &mut self.utilization_ttl_s);
        ov_f64_between(map, "console.vitals_ttl_s", 0.0, 3_600.0, &mut self.vitals_ttl_s);
        ov_usize_between(map, "console.whispers_turns_shown", 1, 1_000, &mut self.whispers_turns_shown);
        ov_usize_between(map, "console.work_rows_shown", 1, 10_000, &mut self.work_rows_shown);
        ov_f64_between(map, "console.work_ttl_s", 0.0, 3_600.0, &mut self.work_ttl_s);
        ov_usize_between(map, "console.workers", 1, 64, &mut self.workers);
        ov_choice(map, "user.mode", &["vibecoder", "engineer"], &mut self.user_mode);
        ov_u16_between(map, "web.default_port", 1, 65_535, &mut self.default_port);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tailnet_overrides_accept_only_a_wholly_valid_allowlist() {
        let validate = |bind, peers| {
            let doc = json!({"console.tailnet_bind": bind, "console.tailnet_peers": peers});
            let raw = doc.as_object().unwrap();
            let mut settings = ConsoleSettings::default();
            settings.apply_overrides(raw);
            settings.validate_tailnet_overrides(raw)
        };
        let bind = json!("100.64.0.0");
        assert_eq!(validate(bind.clone(), json!(["100.64.0.0"])), Ok(()));
        assert_eq!(validate(json!(""), json!([false])), Ok(()));

        for peers in [
            json!(["100.64.0.0", "not-an-address"]),
            json!(["100.64.0.0", false]),
            json!(["100.64.0.0", "127.0.0.1"]),
            json!("100.64.0.0"),
            json!([]),
        ] {
            assert!(
                validate(bind.clone(), peers.clone()).is_err(),
                "accepted {peers}"
            );
        }
        assert!(validate(json!(false), json!(["100.64.0.0"])).is_err());
    }

    #[test]
    fn a_host_override_reaches_each_catalog_key_the_console_holds() {
        let mut settings = ConsoleSettings::default();
        let doc = json!({
            "console.answers_shown": 12,
            "console.chat_reacts": ["ok"],
            "console.notice": "hello",
            "console.render_worker": "on",
            "console.chat_ttl_s": 4.5,
            "console.page_budget_bytes": {"chat": 1000},
            "user.mode": "engineer",
            "web.default_port": 7440,
        });
        settings.apply_overrides(doc.as_object().unwrap());
        assert_eq!(settings.answers_shown, 12);
        assert_eq!(settings.chat_reacts, vec!["ok".to_owned()]);
        assert_eq!(settings.notice, "hello");
        assert_eq!(settings.render_worker, "on");
        assert_eq!(settings.chat_ttl_s, 4.5);
        assert_eq!(settings.budgets.bytes.get("chat"), Some(&1000));
        assert_eq!(settings.budgets.bytes.get("*"), Some(&65_536), "a named page does not wipe the other budgets");
        assert_eq!(settings.user_mode, "engineer");
        assert_eq!(settings.default_port, 7440);

        let mut kept = ConsoleSettings::default();
        kept.apply_overrides(json!({
            "console.answers_shown": 0,
            "console.render_worker": "sideways",
            "user.mode": "nope",
            "web.default_port": 0,
        }).as_object().unwrap());
        assert_eq!(kept.answers_shown, 8, "below the catalog minimum keeps the default");
        assert_eq!(kept.render_worker, "off");
        assert_eq!(kept.user_mode, "vibecoder");
        assert_eq!(kept.default_port, 7433);
    }

    #[test]
    fn sensors_page_uses_refresh_ttl_and_gauge_hold() {
        let settings = ConsoleSettings::default();
        assert_eq!(settings.page_ttl_s("sensors"), settings.refresh_s as f64);
        assert!(settings.page_ttl_s("sensors") > 0.0);
        assert!(settings.effective_ttl_s("sensors", true) >= settings.gauge_refresh_after_s);
    }

    #[test]
    fn pulse_page_uses_refresh_ttl_and_gauge_hold() {
        let settings = ConsoleSettings::default();
        assert_eq!(settings.page_ttl_s("pulse"), settings.refresh_s as f64);
        assert!(settings.page_ttl_s("pulse") > 0.0);
        assert!(settings.effective_ttl_s("pulse", true) >= settings.gauge_refresh_after_s);
    }

    #[test]
    fn trace_page_uses_loop_ttl_and_gauge_hold() {
        let settings = ConsoleSettings::default();
        assert_eq!(settings.page_ttl_s("trace"), settings.loop_ttl_s);
        assert!(settings.page_ttl_s("trace") > 0.0);
        assert!(settings.effective_ttl_s("trace", true) >= settings.gauge_refresh_after_s);
    }

    #[test]
    fn activity_and_progress_pages_use_refresh_ttl_and_gauge_hold() {
        let settings = ConsoleSettings::default();
        for key in ["activity", "progress", crate::console_board::ALIAS_PAGE.key] {
            assert_eq!(settings.page_ttl_s(key), settings.refresh_s as f64, "{key}");
            assert!(settings.page_ttl_s(key) > 0.0, "{key}");
            assert_eq!(
                settings.effective_ttl_s(key, true),
                settings.gauge_refresh_after_s,
                "{key} gauge hold"
            );
        }
    }
}

settings_struct! {
    /// Complete settings for the owner door (`fleetd/defaults.d/owner.json` `owner_web.*`).
    pub struct OwnerDoorSettings {
        bind_host: String = "127.0.0.1".into(),
        host_name: String = default_host_name(),
        port: u16 = 0,
        max_sessions: usize = 256,
        session_ttl_s: u64 = 86_400,
        device_ttl_s: u64 = 7_776_000,
        handoff_ttl_s: u64 = 3_600,
        exchange_ttl_s: u64 = 300,
        verb_timeout_s: u64 = 60,
        read_timeout_s: u64 = 10,
        seat_timeout_s: u64 = 120,
        max_header_bytes: usize = 65_536,
        max_body_bytes: usize = 65_536,
        console_port: u16 = 0,
        receipt_lock_wait_ms: u64 = 5_000,
        receipt_lock_poll_ms: u64 = 10,
        receipt_said_tail: usize = 20,
        config_backups_dir: String = "~/.cache/fleet/config-backups".into(),
        config_backups_shown: usize = 10,
        fleet_cli: String = "fleet".into(),
        mood_stickers: Vec<String> = owned(DEFAULT_MOOD_STICKERS),
        state_root: PathBuf = PathBuf::new(),
    }
}

impl OwnerDoorSettings {
    pub fn canonical_name(&self) -> String {
        let bound = self.bind_host.trim();
        let loopback = if matches!(bound, "::1" | "[::1]" | "::") { "::1" } else { "127.0.0.1" };
        canonical_of(&self.host_name, loopback)
    }

    pub fn receipt_lock_wait(&self) -> Duration { fleetd_infra::time::safe_duration_secs(self.receipt_lock_wait_ms.max(10) as f64 / 1000.0) }
    pub fn receipt_lock_poll(&self) -> Duration { Duration::from_millis(self.receipt_lock_poll_ms.max(1)) }

    /// Overlay `web.bind` (loopback family), `console.host_name` and `owner_web.*` keys from a flat settings map.
    pub fn apply_overrides(&mut self, map: &Map<String, Value>) {
        if let Some(v) = map.get("console.host_name").and_then(Value::as_str) {
            self.host_name = expanded(v);
        }
        if let Some(v) = nonempty_str(map, "owner_web.bind_host") {
            self.bind_host = v.to_owned();
        } else if let Some(v) = map.get("web.bind").and_then(Value::as_str).map(str::trim) {
            self.bind_host = if is_ipv6_loopback(v) { "::1" } else { "127.0.0.1" }.into();
        }
        ov_u16(map, "owner_web.port", &mut self.port);
        if let Some(v) = map.get("owner_web.session_ttl_s").and_then(Value::as_u64).filter(|&n| n > 0) {
            self.session_ttl_s = v;
        }
        ov_u64_between(map, "owner_web.device_ttl_s", 30, 7_776_000, &mut self.device_ttl_s);
        ov_usize_min(map, "owner_web.max_sessions", 1, &mut self.max_sessions);
    }
}
