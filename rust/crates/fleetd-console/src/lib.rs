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
mod his_asks;
mod engine_lands;
pub(crate) mod door_pages;
pub(crate) mod due_truth;
pub mod turnbacks;
pub(crate) mod activity_lanes;
pub(crate) mod activity_page;
pub(crate) mod activity_view;
pub(crate) mod look;
pub(crate) mod look_feed;
pub(crate) mod look_seats;
pub(crate) mod look_home;
pub(crate) mod look_supply;
mod capacity_page;
mod owner_forms;
mod press;
mod seat_refusal;
mod veto;
mod work_page;
pub(crate) mod estate_readers;
pub(crate) mod ops_readings;
pub(crate) mod console_board_g10;
pub mod unanswered;
pub mod health;
pub mod health_page;
pub(crate) mod home_work;
pub(crate) mod map_page;
pub(crate) mod home_path;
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
pub(crate) mod voice_call;
pub(crate) mod voice_front;
pub(crate) mod voice_lookups;
pub(crate) mod voice_stream;
pub(crate) mod voice_tone;

pub use engine_lands::seat_lands;
pub use backing::{
    BackingStore, DecisionCard, OwnerAsk, PageData,
    ReadLimits, SeatRecord, SigningEntry, SigningSeats, SourceReport,
};
pub use chat::{ChatPage, UnreadSummary};
pub use voice_front::LiveBriefing as VoiceBriefing;
pub use voice_lookups::VoiceLookups;
pub use home_work::{TaskHealth, TaskRows, TasksById};
pub use decisions::{ConsoleDoorBackend, DecisionStore};
pub use activity_page::{read as activity_read, PAGE as ACTIVITY_PAGE, PATH as ACTIVITY_PATH};
pub use health::{FrontGaugesSnapshot, FrontHealth, UnansweredCall};
pub use sessions::SessionStore;
pub use cache::{
    over_budget, page_weight, CacheLookup, Held, OverBudgetEntry, PageCache, PageMetrics,
    PageReads, PageTiming, PageWeight, PostWriteInvalidator, WalkTiming,
};
pub use door::{validate_post_shape, BackendOutcome, OwnerDoor, OwnerDoorBackend, WriteReceipt};
pub use http::{
    read_seats_unified, Console, DomainWrite, HttpRequest, OwnerAuthority, SliceRead, WriteError, WriteOutcome, GAUGE_HEADER,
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
pub const VERBS: [&str; 4] = ["q goal", "q board", "q dead-parts", "q turnbacks"];

/// A reader is bound once, from the finished console. A second bind is a fault of the composition: said on a live
/// server, where the first stays, and a panic in a test build.
pub(crate) fn bound_once<T>(cell: &std::sync::OnceLock<T>, value: T, what: &str) -> bool {
    let first = cell.set(value).is_ok();
    if !first {
        eprintln!("fleetd-console: {what} bound a second time; the first binding stays");
        debug_assert!(first, "{what} bound a second time");
    }
    first
}

/// Whether the settings read and name no checkout for `release.follow.repo`.
fn no_checkout_named(global: &std::path::Path) -> bool {
    let text = match fleetd_infra::fs::read_no_follow(&global.join("settings.json"), 1 << 20, false) {
        Ok((bytes, _)) => bytes,
        Err(_) => return matches!(std::fs::symlink_metadata(global.join("settings.json")), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
    };
    serde_json::from_slice::<serde_json::Value>(&text)
        .is_ok_and(|doc| doc.is_object() && doc.get("release.follow.repo").is_none_or(|v| v == ""))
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
            boards: std::sync::OnceLock::new(),
        }
    }

    /// Bind the served console's board reader, once.
    pub fn bind_boards(&self, reader: BoardReader) {
        bound_once(&self.boards, reader, "the board reader");
    }

    fn board(&self, name: &str) -> Result<serde_json::Value, String> {
        self.boards.get().ok_or("no console is served on this front, so nothing was read")?(name)
    }

    /// The answer to one of [`VERBS`].
    fn answer(&self, words: &[String]) -> fleetd_infra::duty::CliAnswer {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        match words.iter().position(|w| matches!(*w, "goal" | "board" | "dead-parts" | "turnbacks")) {
            Some(at) if words[at] == "board" => self.board_answer(&words[at + 1..]),
            Some(at) if words[at] == "dead-parts" => self.dead_parts_answer(&words[at + 1..]),
            Some(at) if words[at] == "turnbacks" => self.turnbacks_answer(&words[at + 1..]),
            at => self.goal_answer(&words[at.map_or(words.len(), |at| at + 1)..]),
        }
    }

    /// `fleet q dead-parts [--json]`: the reach check's dead-parts count and its largest five, as one JSON line.
    fn dead_parts_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        if let Some(bad) = args.iter().find(|a| **a != "--json") {
            return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q dead-parts: unknown argument {bad}; usage: fleet q dead-parts [--json]"));
        }
        let path = self.decisions.global_dir().join("dead-parts.json");
        let bytes = match fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) {
            Ok((b, _)) => b,
            // Only a check behind main of a named checkout writes it: with none named and no file, there is no count to
            // be had yet. With one named, or settings that do not read, the absence is told.
            Err(_) if matches!(std::fs::symlink_metadata(&path), Err(gone) if gone.kind() == std::io::ErrorKind::NotFound) && no_checkout_named(self.decisions.global_dir()) => {
                return fleetd_infra::duty::CliAnswer::out(0, vec![serde_json::json!({"none": "no checkout is named, so no check has counted unused code"}).to_string()]);
            }
            Err(e) => return fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q dead-parts: {} did not read ({e}), so no count was measured", path.display())),
        };
        let doc: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q dead-parts: {} is not JSON ({e})", path.display())),
        };
        let count = doc.get("count").and_then(serde_json::Value::as_u64);
        let largest = doc.get("largest").and_then(serde_json::Value::as_array);
        let lines = doc.get("lines").and_then(serde_json::Value::as_u64);
        let head = doc.get("head").and_then(serde_json::Value::as_str).map(str::to_owned);
        match (count, largest) {
            (Some(count), Some(largest)) => {
                let line = serde_json::json!({"count": count, "lines": lines, "head": head, "largest": largest.iter().take(5).cloned().collect::<Vec<_>>()});
                fleetd_infra::duty::CliAnswer::out(0, vec![line.to_string()])
            }
            _ => fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q dead-parts: {} holds no count or largest", path.display())),
        }
    }

    fn turnbacks_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        let write = args.contains(&"--write-page");
        if let Some(bad) = args.iter().find(|a| **a != "--json" && **a != "--write-page") {
            return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q turnbacks: unknown argument {bad}; usage: fleet q turnbacks [--json] [--write-page]"));
        }
        let now = fleetd_infra::time::now_epoch();
        let last = now;
        let first = now - 25.0 * 86_400.0;
        let product = fleetd_store::settings::products::fleet_at(self.decisions.global_dir());
        let stamp = |at: f64| fleetd_infra::time::epoch_ts_f64(at);
        let realm_setting = |key: &str| fleetd_store::settings::products::host_setting(self.decisions.global_dir(), key);
        let realms = fleetd_seats::realms::Realms {
            global: self.decisions.global_dir(),
            state_root: self.decisions.state_root(),
            chat_dir: None,
            setting: &realm_setting,
            now,
        };
        let claims = realms.claims();
        let ledger = turnbacks::from_ledger(&product, &stamp(first), &stamp(last), &claims);
        let git = fleetd_store::settings::products::host_setting(self.decisions.global_dir(), "release.follow.repo")
            .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
            .filter(|repo| std::path::Path::new(repo).is_dir())
            .map_or_else(Vec::new, |repo| turnbacks::from_git(std::path::Path::new(&repo), first, last, &claims));
        let scanned_git = !git.is_empty();
        let all = ledger.into_iter().chain(git).collect::<Vec<_>>();
        let (cells, dearest) = turnbacks::table(&all);
        let page = turnbacks::page(first, last, &cells, &dearest, scanned_git);
        if write {
            let dirs = realm_setting(fleetd_seats::fold::JOURNAL_DIRS_SETTING);
            let name = format!("{}-turnbacks.md", fleetd_infra::time::epoch_ts_f64(last).replace('-', ""));
            match turnbacks::write_page(dirs.as_ref(), &name, &page) {
                Ok(path) => return fleetd_infra::duty::CliAnswer::out(0, vec![format!("wrote {}", path.display())]),
                Err(why) => return fleetd_infra::duty::CliAnswer::refuse(1, format!("fleet q turnbacks: {why}")),
            }
        }
        let rows: Vec<serde_json::Value> = cells.iter().map(|((week, realm), cell)| serde_json::json!({
            "week": week, "realm": realm, "turned_back": cell.turned_back, "named": cell.named, "unnamed": cell.unnamed,
        })).collect();
        fleetd_infra::duty::CliAnswer::out(0, vec![serde_json::json!({
            "turned_back": cells.values().map(|c| c.turned_back).sum::<usize>(),
            "named": cells.values().map(|c| c.named).sum::<usize>(),
            "unnamed": cells.values().map(|c| c.unnamed).sum::<usize>(),
            "rows": rows,
        }).to_string()])
    }

    fn goal_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        if let Some(bad) = args.iter().find(|a| **a != "--json") {
            return fleetd_infra::duty::CliAnswer::refuse(2, format!("fleet q goal: unknown argument {bad}; usage: fleet q goal [--json]"));
        }
        fleetd_infra::duty::CliAnswer::refuse(
            1,
            "fleet q goal: the 0.1 rollout gate board is retired; live readings live on /health, /health?tab=release, /landed, /nodes, and `fleet q stack`".into(),
        )
    }

    /// `fleet q board health`: the page's JSON, whole, on one line; `opens`: which pages a signed-in person opened.
    fn board_answer(&self, args: &[&str]) -> fleetd_infra::duty::CliAnswer {
        const USAGE: &str = "usage: fleet q board health (its JSON on one line) | opens (pages opened, as lines)";
        let name = match args {
            [name] | [name, "--json"] | ["--json", name] if ["health", "opens"].contains(name) => name,
            ["progress"] | ["progress", "--json"] | ["--json", "progress"] => {
                return fleetd_infra::duty::CliAnswer::refuse(
                    1,
                    "fleet q board progress: the 0.1 rollout gate board is retired; use `fleet q board health`, `/health?tab=release`, `/landed`, `/nodes`, or `/activity`".into(),
                );
            }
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

#[cfg(test)]
mod dead_parts_none_tests {
    use super::*;

    /// danger: false-green: a missing count is "none yet" only where no checkout is named; a count that is gone with one
    /// named, or a file that does not read, still refuses.
    #[test]
    fn a_missing_count_is_none_only_with_no_checkout_named() {
        let dir = std::env::temp_dir().join(format!("fleetd-deadparts-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let duty = ConsoleDuty::new(&dir, &dir, &dir);
        let rc = || duty.dead_parts_answer(&["--json"]);
        assert_eq!(rc().rc, 0, "nothing set");
        std::fs::write(dir.join("settings.json"), r#"{"release.follow.repo":"/srv/x"}"#).unwrap();
        assert_eq!(rc().rc, 1, "a checkout is named");
        std::fs::write(dir.join("settings.json"), "{").unwrap();
        assert_eq!(rc().rc, 1, "settings do not read");
        std::fs::remove_file(dir.join("settings.json")).unwrap();
        std::fs::write(dir.join("dead-parts.json"), "{").unwrap();
        assert_eq!(rc().rc, 1, "a torn count");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: the count alone says how many parts stand, never which tree the reading judged.
    #[test]
    fn the_reading_says_the_tree_it_judged() {
        let dir = std::env::temp_dir().join(format!("fleetd-deadparts-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("dead-parts.json"),
            r#"{"count":186,"lines":1898,"head":"1f004207c7df6011abc6d982136102a8f2d16f99","largest":[{"file":"a","kind":"script","line":1,"lines":269,"name":"a"}]}"#,
        )
        .unwrap();
        let duty = ConsoleDuty::new(&dir, &dir, &dir);
        let ans = duty.dead_parts_answer(&["--json"]);
        assert_eq!(ans.rc, 0, "the reading reads");
        let doc: serde_json::Value = serde_json::from_str(&ans.lines.join("\n")).expect("one JSON line");
        assert_eq!(doc["count"], 186);
        assert_eq!(doc["lines"], 1898, "the reading's own lines ride with the count");
        assert_eq!(doc["head"], "1f004207c7df6011abc6d982136102a8f2d16f99", "the head it judged rides with the count");
        assert_eq!(doc["largest"].as_array().map(|a| a.len()), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
