//! Duty 12: console. PLAN.md names the duty and its line budget (checks/budgets.json);
//! DECISIONS.md (plan home) governs. The crate owns the browser surface, Owner Door, bounded TTL page
//! cache, weight/latency budgets, and admission seam, not the domain facts or domain mutations
//! behind neighbouring duties.

#![forbid(unsafe_code)]

pub mod backing;
pub mod cache;
pub mod chat;
pub mod console_follow;
pub mod decisions;
pub mod door;
pub(crate) mod door_pages;
pub(crate) mod estate_readers;
pub mod gen5_board;
pub(crate) mod gen5_board_g10;
pub mod health;
pub(crate) mod home_work;
pub mod http;
pub mod listen;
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
pub(crate) mod pages_tail_gen3;
pub(crate) mod projects;
pub mod registry;
pub mod render;
pub mod seat_card;
pub mod seat_culture;
pub(crate) mod roster;
pub mod seat_walk;
pub(crate) mod seat_rest;
pub(crate) mod seats_readiness;
pub(crate) mod sensors;
pub mod sessions;
pub mod settings;
pub(crate) mod gen5_board_g9;

pub use backing::{
    BackingStore, DecisionCard, EventReceipt, OwnerAsk, PageData,
    ReadLimits, SeatRecord, SourceReport,
};
pub use chat::{ChatPage, UnreadSummary};
pub use home_work::TaskRows;
pub use decisions::{ConsoleDoorBackend, DecisionStore};
pub use gen5_board::{Gen5Board, Gen5Sources};
pub use health::{FrontGaugesSnapshot, FrontHealth, UnansweredCall};
pub use sessions::SessionStore;
pub use cache::{
    over_budget, page_weight, CacheLookup, OverBudgetEntry, PageCache, PageMetrics,
    PageTiming, PageWeight, PostWriteInvalidator, WalkTiming,
};
pub use door::{validate_post_shape, BackendOutcome, OwnerDoor, OwnerDoorBackend, WriteReceipt};
pub use http::{
    Console, DomainWrite, HttpRequest, OwnerAuthority, SliceRead, WriteError, WriteOutcome, GAUGE_HEADER,
    WALK_HEADER,
};
pub use listen::{
    bind_local_ipc, host_allowed, is_loopback_name, is_loopback_peer, is_tailnet_ip,
    start_console_http, start_door_http, validate_tailnet_door, ConnGuard, ConnectionLimiter,
    HttpServerHandle, ListenerKind, StreamGuard, TailnetDoor,
};
pub use live::{LiveSources, LocalOp, OwnerVerb, SettingsRead};
pub use registry::{
    default_write_routes, experimental_pages_json, page_by_key, page_groups_json, pages_json, Page,
    SourceKind, ACTUATOR_ROUTES, CHAT_ROUTES, CONSOLE_WRITE_ROUTES, DECIDE_ROUTES, EXPERT_ROUTES,
    KNOWN_GET_API_ENDPOINTS, KNOWN_POST_ENDPOINTS, MODEL_ROUTES, PAGES,
};
pub use render::{
    make_read_only, render_html, render_html_with_meta, render_json_envelope, render_part_html,
    RenderOptions, ShellMeta, Stamp,
};
pub use settings::{ConsoleSettings, OwnerDoorSettings, PageBudgets};

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "console";

/// Duty 12 plugged into `fleetd-front`'s composition (`duties_at`).
///
/// Mirrors gen3 `compose()` (`fleetd/console.py:16-17`): constructs the console's domain
/// backing stores (`ChatPage`, `DecisionStore`) without binding TCP ports; `fleetd-front`
/// binds and serves the console and owner-door HTTP listeners on `server::start`.
pub struct ConsoleDuty {
    chat: std::sync::Arc<ChatPage>,
    decisions: std::sync::Arc<DecisionStore>,
}

impl ConsoleDuty {
    pub fn new(global: &std::path::Path, state_root: &std::path::Path, chat_dir: &std::path::Path) -> Self {
        Self {
            chat: std::sync::Arc::new(ChatPage::with_settings_root(chat_dir, state_root, global)),
            decisions: std::sync::Arc::new(DecisionStore::new(
                global.to_path_buf(),
                chat_dir.to_path_buf(),
                state_root.to_path_buf(),
            )),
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

    fn call(&self, _call: &fleetd_infra::duty::Call<'_>) -> Result<serde_json::Value, fleetd_infra::duty::Refusal> {
        Err(fleetd_infra::duty::Refusal::new("unsupported_operation"))
    }

    fn writes(&self, _op: &str) -> Option<fleetd_infra::duty::Writes> {
        None
    }
}
