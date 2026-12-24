//! Duty 12: console.

#![forbid(unsafe_code)]

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;

pub mod backing;
pub mod cache;
#[cfg(test)]
#[path = "../../../testsupport/census_row.rs"]
mod census_row;
pub mod chat;
pub(crate) mod chat_image;
pub mod console_follow;
pub mod decisions;
pub mod door;
mod engine_lands;
pub(crate) mod dropped_sections;
pub mod goal;
pub(crate) mod door_pages;
pub(crate) mod due_truth;
pub(crate) mod activity_lanes;
pub(crate) mod activity_page;
pub(crate) mod look;
pub(crate) mod look_feed;
pub(crate) mod look_seats;
pub(crate) mod look_home;
pub(crate) mod look_supply;
mod capacity_page;
mod owner_forms;
mod press;
mod seat_refusal;
mod work_page;
pub(crate) mod estate_readers;
pub mod console_board;
pub(crate) mod console_board_g10;
pub mod health;
pub mod health_page;
pub(crate) mod home_work;
pub(crate) mod map_page;
pub mod http;
pub mod listen;
pub mod land_share;
pub mod live;
pub mod navplan;
pub(crate) mod node_history;
pub(crate) mod nodes_page;
pub(crate) mod owner_reads;
pub(crate) mod owner_writes;
pub(crate) mod owner_writes_b2;
pub(crate) mod page_opens;
pub(crate) mod pages_b1;
pub(crate) mod pages_b2;
pub(crate) mod pages_ops_supply;
pub(crate) mod pages_people_trace;
pub(crate) mod pages_sensors_util;
pub(crate) mod pages_tail;
pub(crate) mod projects;
pub(crate) mod rainbow_compact;
pub mod registry;
pub mod render;
pub mod seat_card;
pub(crate) mod seat_carry;
pub mod seat_culture;
pub(crate) mod roster;
mod said_twice;
pub mod seat_walk;
pub(crate) mod seat_rest;
pub(crate) mod seats_readiness;
pub(crate) mod sensors;
pub mod sessions;
pub mod settings;
pub(crate) mod signed;
pub mod push;
pub mod tls;
pub(crate) mod voice_front;
pub(crate) mod console_board_g9;

pub use engine_lands::seat_lands;
pub use backing::{
    BackingStore, DecisionCard, OwnerAsk, PageData,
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
    over_budget, page_weight, CacheLookup, Held, OverBudgetEntry, PageCache, PageMetrics,
    PageReads, PageTiming, PageWeight, PostWriteInvalidator, WalkTiming,
};
pub use door::{validate_post_shape, BackendOutcome, OwnerDoor, OwnerDoorBackend, WriteReceipt};
pub use http::{
    Console, DomainWrite, HttpRequest, OwnerAuthority, SliceRead, WriteError, WriteOutcome, GAUGE_HEADER,
    WALK_HEADER,
};
pub use listen::{
    host_allowed, is_loopback_name, is_loopback_peer, is_tailnet_ip,
    start_console_http, start_console_tls_http, start_door_http, validate_tailnet_door, ConnGuard,
    ConnectionLimiter, HttpServerHandle, ListenerKind, StreamGuard, TailnetDoor,
};
pub use live::{LiveSources, LocalOp, OwnerVerb, SettingsRead};
pub use push::PushHub;
pub use tls::{TlsMaterial, TlsStream, wrap_server};
pub use registry::{
    default_write_routes, experimental_pages_json, page_by_key, page_groups_json, pages_json, served_pages, Page,
    SourceKind, ACTUATOR_ROUTES, CHAT_ROUTES, DECIDE_ROUTES, EXPERT_ROUTES,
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
    /// The served console's board reader (`fleet q goal`, `fleet q board`), bound by the front once the console is built:
    /// a board is the page's own read (health, seats, in-process ops), which only the served console holds.
    boards: std::sync::OnceLock<BoardReader>,
}

/// The served console's boards by name ([`Console::board`]), read on demand.
pub type BoardReader = std::sync::Arc<dyn Fn(&str) -> Result<serde_json::Value, String> + Send + Sync>;

/// The verbs this duty answers.
pub const VERBS: [&str; 2] = ["q goal", "q board"];

impl ConsoleDuty {
    pub fn new(global: &std::path::Path, state_root: &std::path::Path, chat_dir: &std::path::Path) -> Self {
        Self {
            chat: std::sync::Arc::new(ChatPage::with_settings_root(chat_dir, state_root, global)),
            decisions: std::sync::Arc::new(DecisionStore::new(
                global.to_path_buf(),
                chat_dir.to_path_buf(),
                state_root.to_path_buf(),
            )),
            boards: std::sync::OnceLock::new(),
        }
    }

    /// Bind the served console's board reader. The first binding wins.
    pub fn bind_boards(&self, reader: BoardReader) {
        let _ = self.boards.set(reader);
    }

    fn board(&self, name: &str) -> Result<serde_json::Value, String> {
        self.boards.get().ok_or("no console is served on this front, so nothing was read")?(name)
    }

    /// The answer to one of [`VERBS`].
    fn answer(&self, words: &[String]) -> fleetd_infra::duty::CliAnswer {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        match words.iter().position(|w| matches!(*w, "goal" | "board")) {
            Some(at) if words[at] == "board" => self.board_answer(&words[at + 1..]),
            at => self.goal_answer(&words[at.map_or(words.len(), |at| at + 1)..]),
        }
    }

    /// `fleet q goal [--json]`: the card as one JSON line, or its text.
    fn goal_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        if let Some(bad) = args.iter().find(|a| **a != "--json") {
            return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q goal: unknown argument {bad}; usage: fleet q goal [--json]"));
        }
        let card = match self.board("progress") {
            Ok(board) => board["data"]["card"].clone(),
            Err(why) => return fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q goal: {why}, so no gate was graded")),
        };
        let lines = if args.contains(&"--json") { vec![card.to_string()] } else { goal::lines(&card) };
        fleetd_infra::duty::CliAnswer::out(0, lines)
    }

    /// `fleet q board progress|health`: the page's JSON, whole, on one line; `opens`: which pages a signed-in person opened.
    fn board_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        const USAGE: &str = "usage: fleet q board progress|health (its JSON on one line) | opens (pages opened, as lines)";
        let name = match args {
            [name] | [name, "--json"] | ["--json", name] if ["progress", "health", "opens"].contains(name) => name,
            _ => return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q board: {USAGE}")),
        };
        match self.board(name) {
            Ok(board) => {
                let lines = match board["lines"].as_array() {
                    Some(lines) if *name == "opens" && !args.contains(&"--json") => lines.iter().filter_map(|l| l.as_str().map(str::to_owned)).collect(),
                    _ => vec![board.to_string()],
                };
                fleetd_infra::duty::CliAnswer::out(0, lines)
            }
            Err(why) => fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q board {name}: {why}")),
        }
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
        Ok(self.answer(&call.words()).to_value())
    }

    fn writes(&self, op: &str) -> Option<fleetd_infra::duty::Writes> {
        // Both verbs only read.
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
