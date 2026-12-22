//! Duty 12: console.

#![forbid(unsafe_code)]

pub mod backing;
pub mod cache;
pub mod chat;
pub mod console_follow;
pub mod decisions;
pub mod door;
pub(crate) mod dropped_sections;
pub mod goal;
pub(crate) mod door_pages;
pub(crate) mod due_truth;
pub(crate) mod activity_page;
pub(crate) mod look;
pub(crate) mod estate_readers;
pub mod console_board;
pub(crate) mod console_board_g10;
pub mod health;
pub(crate) mod home_work;
pub(crate) mod map_page;
pub mod http;
pub mod listen;
pub mod land_share;
pub mod land_flow;
pub mod live;
pub mod navplan;
pub(crate) mod node_history;
pub(crate) mod owner_reads;
pub(crate) mod owner_writes;
pub(crate) mod owner_writes_b2;
pub(crate) mod pages_b1;
pub(crate) mod pages_b2;
pub(crate) mod pages_ops_supply;
pub(crate) mod pages_people_trace;
pub(crate) mod pages_sensors_util;
pub(crate) mod pages_tail;
pub(crate) mod projects;
pub mod registry;
pub mod render;
pub mod seat_card;
pub(crate) mod seat_carry;
pub mod seat_culture;
pub(crate) mod roster;
pub mod seat_walk;
pub(crate) mod seat_rest;
pub(crate) mod seats_readiness;
pub(crate) mod sensors;
pub mod sessions;
pub mod settings;
pub mod tls;
pub(crate) mod voice_front;
pub(crate) mod console_board_g9;

pub use backing::{
    BackingStore, DecisionCard, EventReceipt, OwnerAsk, PageData,
    ReadLimits, SeatRecord, SigningEntry, SigningSeats, SourceReport,
};
pub use chat::{ChatPage, UnreadSummary};
pub use voice_front::LiveBriefing as VoiceBriefing;
pub use home_work::TaskRows;
pub use decisions::{ConsoleDoorBackend, DecisionStore};
/// The board's host file under the estate's global dir (crate::console_board::CONFIG_FILE), for callers that plant one.
pub use console_board::{ConsoleBoard, ConsoleSources, CONFIG_FILE as BOARD_HOST_FILE, PAGE as BOARD_PAGE};
pub use activity_page::{enrich as activity_enrich, PAGE as ACTIVITY_PAGE, PATH as ACTIVITY_PATH};
pub use health::{FrontGaugesSnapshot, FrontHealth, UnansweredCall};
pub use sessions::SessionStore;
pub use cache::{
    over_budget, page_weight, CacheLookup, OverBudgetEntry, PageCache, PageMetrics,
    PageReads, PageTiming, PageWeight, PostWriteInvalidator, WalkTiming,
};
pub use door::{validate_post_shape, BackendOutcome, OwnerDoor, OwnerDoorBackend, WriteReceipt};
pub use http::{
    Console, DomainWrite, HttpRequest, OwnerAuthority, SliceRead, WriteError, WriteOutcome, GAUGE_HEADER,
    WALK_HEADER,
};
pub use listen::{
    bind_local_ipc, host_allowed, is_loopback_name, is_loopback_peer, is_tailnet_ip,
    start_console_http, start_console_tls_http, start_door_http, validate_tailnet_door, ConnGuard,
    ConnectionLimiter, HttpServerHandle, ListenerKind, StreamGuard, TailnetDoor,
};
pub use live::{LiveSources, LocalOp, OwnerVerb, SettingsRead};
pub use tls::{TlsMaterial, TlsStream, wrap_server};
pub use registry::{
    default_write_routes, experimental_pages_json, page_by_key, page_groups_json, pages_json, Page,
    SourceKind, ACTUATOR_ROUTES, CHAT_ROUTES, CONSOLE_WRITE_ROUTES, DECIDE_ROUTES, EXPERT_ROUTES,
    KNOWN_GET_API_ENDPOINTS, KNOWN_POST_ENDPOINTS, MODEL_ROUTES, PAGES,
};
pub use render::{
    make_read_only, render_html_with_meta, render_json_envelope, render_part_html,
    RenderOptions, ShellMeta, Stamp,
};
pub use settings::{ConsoleSettings, OwnerDoorSettings, PageBudgets};

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "console";

/// Duty 12 plugged into `fleetd-front`'s composition (`duties_at`).
pub struct ConsoleDuty {
    chat: std::sync::Arc<ChatPage>,
    decisions: std::sync::Arc<DecisionStore>,
    /// The served console's card reader (`fleet q goal`), bound by the front once the console is built: the card is
    /// the progress board's own read (health, seats, in-process ops), which only the served console holds.
    goal: std::sync::OnceLock<GoalReader>,
}

/// The served console's release-gate card (crate::goal), read on demand.
pub type GoalReader = std::sync::Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

/// The verbs this duty answers.
pub const VERBS: [&str; 1] = ["q goal"];

impl ConsoleDuty {
    pub fn new(global: &std::path::Path, state_root: &std::path::Path, chat_dir: &std::path::Path) -> Self {
        Self {
            chat: std::sync::Arc::new(ChatPage::with_settings_root(chat_dir, state_root, global)),
            decisions: std::sync::Arc::new(DecisionStore::new(
                global.to_path_buf(),
                chat_dir.to_path_buf(),
                state_root.to_path_buf(),
            )),
            goal: std::sync::OnceLock::new(),
        }
    }

    /// Bind the served console's card reader. The first binding wins.
    pub fn bind_goal(&self, reader: GoalReader) {
        let _ = self.goal.set(reader);
    }

    /// `fleet q goal [--json]`: the card as one JSON line, or its text.
    fn goal_answer(&self, words: &[String]) -> fleetd_infra::duty::CliAnswer {
        let args: Vec<&str> = words.iter().map(String::as_str).skip_while(|w| *w != "goal").skip(1).collect();
        if let Some(bad) = args.iter().find(|a| **a != "--json") {
            return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q goal: unknown argument {bad}; usage: fleet q goal [--json]"));
        }
        let Some(read) = self.goal.get() else {
            return fleetd_infra::duty::CliAnswer::refuse(1, "fleet q goal: no console is served on this front, so no board read the gates; nothing was read".into());
        };
        let card = read();
        if card.is_null() {
            return fleetd_infra::duty::CliAnswer::refuse(1, "fleet q goal: the progress board is off here (no host file), so no gate was graded".into());
        }
        let lines = if args.contains(&"--json") { vec![card.to_string()] } else { goal::lines(&card) };
        fleetd_infra::duty::CliAnswer::out(0, lines)
    }

    pub fn chat(&self) -> std::sync::Arc<ChatPage> {
        std::sync::Arc::clone(&self.chat)
    }

    pub fn decisions(&self) -> std::sync::Arc<DecisionStore> {
        std::sync::Arc::clone(&self.decisions)
    }
}

impl fleetd_infra::duty::Duty for ConsoleDuty {
    fn number(&self) -> u8 {
        12
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn call(&self, call: &fleetd_infra::duty::Call<'_>) -> Result<serde_json::Value, fleetd_infra::duty::Refusal> {
        if call.op != fleetd_infra::duty::WORDS_OP {
            return Err(fleetd_infra::duty::Refusal::new("unsupported_operation"));
        }
        Ok(self.goal_answer(&call.words()).to_value())
    }

    fn writes(&self, op: &str) -> Option<fleetd_infra::duty::Writes> {
        // `fleet q goal` only reads.
        (op == fleetd_infra::duty::WORDS_OP).then_some(read_only as fleetd_infra::duty::Writes)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// The classifier of a duty whose verbs only read: no call writes.
fn read_only(_request: &serde_json::Map<String, serde_json::Value>) -> bool {
    false
}
