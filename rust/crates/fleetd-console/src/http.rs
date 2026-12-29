//! Bounded HTTP/1.1 console surface, SSE room stream, fragment parts, and write admission.

use crate::backing::{BackingStore, PageData, ReadLimits};
use crate::chat::{ChatPage, UnreadCache, UnreadSummary, VoiceTurnMeta};
use crate::decisions::DecisionStore;
use crate::cache::{
    over_budget, page_weight, ColdLookup, FillPool, Held, PageCache, PageMetrics, PostWriteInvalidator,
};
use crate::health::FrontHealth;
use crate::listen::{
    host_allowed, host_is_name, is_local_name, is_navigation, host_printable, is_loopback_name, is_loopback_peer, normalize_ip, split_host,
    validate_tailnet_door, ConnectionLimiter, ListenerKind, TailnetDoor,
};
use crate::registry::{page_by_key, Page, ACTUATOR_ROUTES, EXPERT_ROUTES, MODEL_ROUTES};
use crate::render::{
    make_read_only, render_html_with_meta, sign_in_card, sign_out_line, signed_in_line, unmapped_note, Entry, render_json_envelope, render_part_html,
    shipped_js, RenderOptions, ShellMeta, Stamp,
};
use crate::sessions::windows::WindowKind;
use crate::settings::ConsoleSettings;
use fleetd_chat::store::PostGate;
use fleetd_infra::ownerwords::{Sender, SentFrom};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};

mod calls;
pub use calls::CallLine;
mod device;
mod enrolment;
mod window;
pub(crate) use device::enrolled;
pub use device::{unidentified, DeviceMatch, OwnerDevice};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub const WALK_HEADER: &str = "x-fleet-walk";
pub const GAUGE_HEADER: &str = "x-fleet-gauge";

pub trait OwnerAuthority: Send + Sync {
    /// Whether the `fleet_owner` cookie's token is a live owner session. There is no
    /// implicit or default identity; an absent or invalid token is always `false`.
    fn valid_owner_session(&self, token: &str) -> bool;
    fn device_read(&self, _path: &str, _param: &str) -> Result<Value, (u16, String)> {
        Err((404, "no such page".into()))
    }
    fn sign_out_device(&self, _token: &str) -> Option<String> { None }
    fn mint_device_cookie(&self, _binding: &str) -> Option<String> { None }
    fn valid_device_cookie(&self, _token: &str, _binding: &str) -> bool { false }
    fn renew_device_cookie(&self, _token: &str, _binding: &str) -> Option<String> { None }
    fn record_console_write(&self, _path: &str, _status: u16, _device: &str) -> io::Result<()> {
        Err(io::Error::other("no owner receipt writer"))
    }
    fn door_url(&self) -> Option<String> { None }
    fn signs_in_owner(&self) -> bool { false }
    fn handoff_cookie(&self, _code: &str) -> Option<String> { None }
}

#[derive(Clone, Debug)]
pub struct WriteOutcome {
    pub status: u16,
    pub body: Value,
}

#[derive(Clone, Debug)]
pub struct WriteError {
    pub status: u16,
    pub error: String,
    pub code: Option<String>,
}

impl WriteError {
    pub fn new(status: u16, error: impl Into<String>, code: Option<&str>) -> Self {
        Self { status, error: error.into(), code: code.map(str::to_owned) }
    }

    pub fn unknown(why: impl Into<String>) -> Self {
        Self { status: 503, error: format!("Outcome UNKNOWN: {}", why.into()), code: Some("unknown".into()) }
    }
}

pub trait DomainWrite: Send + Sync {
    /// The one domain-write seam. Console admission never mutates; a route reaches this
    /// exactly once after peer, Host, Origin, Sec-Fetch-Site, Content-Type, owner-session,
    /// and page-token authority all pass.
    fn write(&self, path: &str, payload: Value) -> Result<WriteOutcome, WriteError>;
}

pub struct Console {
    state_root: PathBuf,
    settings: ConsoleSettings,
    write_token: String,
    tailnet: Option<TailnetDoor>,
    tailnet_name: String,
    /// Why the TLS listener is not up although `console.tls` is on ([`Self::note_tls_down`]).
    tls_down: std::sync::OnceLock<&'static str>,
    owner_device: Option<device::Lookup>,
    device_os: Option<DeviceOs>,
    windows: Arc<crate::sessions::windows::Windows>,
    window_changes: Mutex<()>,
    calls: Arc<calls::Calls>,
    enrolment: Arc<enrolment::Ledger>,
    lan_bind: Option<IpAddr>,
    store: BackingStore,
    cache: Arc<PageCache>,
    fills: Arc<FillPool>,
    metrics: Arc<PageMetrics>,
    limiter: Arc<ConnectionLimiter>,
    authority: Arc<dyn OwnerAuthority>,
    writer: Arc<dyn DomainWrite>,
    chat: Option<Arc<ChatPage>>,
    decisions: Option<Arc<DecisionStore>>,
    push: Option<Arc<crate::push::PushHub>>,
    front_health: Option<Arc<dyn FrontHealth>>,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>,
    tasks: Option<crate::home_work::TaskRows>,
    due_truth: Option<crate::home_work::TaskRows>,
    task_health: Option<crate::home_work::TaskHealth>,
    child_census: Option<Arc<dyn crate::seat_walk::ChildCensus>>,
    roster_sources: Option<Arc<crate::seat_walk::RosterSources>>,
    live: crate::live::LiveSources,
    board_cache: crate::live::BoardCache,
    unread_cache: Arc<Mutex<UnreadCache>>,
    voice_briefing_cache: Mutex<Option<(std::time::Instant, crate::voice_front::LiveBriefing)>>,
    /// Cache generation of `"seats"` last returned by [`Self::seat_dots`]: lets the watcher reuse a
    /// newer warm/SWR fill (including [`Self::warm_on_start`]) while forcing a fresh read on an
    /// immediate post-remedy re-check of the same generation.
    last_dots_gen: AtomicU64,
}

/// A socket's device as the tailnet daemon knows it: (stable node ID, operating system).
pub type DeviceOs = Arc<dyn Fn(SocketAddr) -> Option<(String, String)> + Send + Sync>;

static CHAT_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_chat.css")]));
const LOOK_HOME_CSS: &str = include_str!("../assets/console_look_home.css");
static HOME_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, LOOK_HOME_CSS, include_str!("../assets/console_homegrid.css")]));
static ON_YOU_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_on_you.css")]));
static SEATS_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_look.css"), include_str!("../assets/console_seats.css")]));
/// The rules only one view of /seats draws, after the shared sheet: the Team tab's and one agent's page's.
static TEAM_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_team.css")]));
static AGENT_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_agent.css")]));
const LOOK_CSS: &str = concat!(include_str!("../assets/console_look.css"), include_str!("../assets/console_charts.css"));
static PRESS_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[crate::press::CSS]));
static NODES_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_nodes.css")]));
static NODES_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_nodes.js")]));
static SUPPLY_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_supply.css")]));
/// Capacity draws the choices about its pools as the Choices page draws its own.
static CAPACITY_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_supply.css"), include_str!("../assets/console_guards.css")]));
static ACTIVITY_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_activity.css")]));
static SIGNING_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_signing.css")]));
static GUARDS_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_guards.css")]));
static HEALTH_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_health.css")]));
const HOMEGRID_CSS: &[u8] = include_bytes!("../assets/console_homegrid.css");
const HOMEGRID_JS: &[u8] = include_bytes!("../assets/console_homegrid.js");
const VOICE_CSS: &[u8] = include_bytes!("../assets/console_voice.css");
const VOICE_STT_PATH: &str = "/api/owner/voice/stt";
const VOICE_EOT_PATH: &str = "/api/owner/voice/eot";
/// He begins to speak in the voice call: the quick model reads its prompt ahead (`ChatPage::voice_warm`). Answered at once.
const VOICE_WARM_PATH: &str = "/api/owner/voice/warm";
const VOICE_CALL_PATH: &str = "/api/owner/voice/call";
const VOICE_TTS_PATH: &str = "/api/owner/voice/tts";
/// A picture pasted into the chat box (crate::chat_image): the raw bytes as `image/*`, admitted like every owner write.
const CHAT_IMAGE_PATH: &str = "/api/owner/chat/image";
/// How long the sound of a voice request may stand still on its way up: as long as the page itself waits (LINE_WAIT_MS).
const VOICE_LINE_WAIT: Duration = Duration::from_secs(20);
/// The ceiling on one voice/stt request body (4 MiB).
const VOICE_STT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// On Home and On you, the pages whose first line says who is signed in.
const SIGN_OUT_JS: &str = include_str!("../assets/console_sign_out.js");
static SHELL_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js")]));
/// The script every console page asks for by address, so it weighs the page nothing: the press is busy at once and its
/// script comes when the page is there (console_hold.js), then the line that sends this device messages.
static PUSH_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console_hold.js"), include_str!("../assets/console_push.js")]));
/// The Agents page: a press on a row's act or its Send has console_seats.js, so the page's own script stays in budget.
static SEATS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), SEATS_PRESS, BOX_PRESS]));
/// In braces: a click handler that returns false stops the click, so a bare `matches(..)&&` made every link and fold dead.
const SEATS_PRESS: &str = r#"onclick=({target:b})=>{b.matches("[data-act]")&&hold(b,"/console_seats.js")};document.querySelector("form[data-seat]")&&import("/console_box.js");"#;
/// Quoting the words he marked and adding a picture, in the box on Chat and on an agent's page: console_box.js, asked for
/// when he first marks a word or steps into the box, as an agent's page is drawn (SEATS_PRESS: his first tap on a sentence
/// quotes it), and by the press on Picture itself (crate::look_seats::PICTURE).
const BOX_PRESS: &str = r#"document.onselectionchange=()=>import("/console_box.js");"#;
/// Every table sorts and folds the same way; what does it is one file any page with a table asks for, lazily, so the
/// widget's own bytes stay out of the page's inline script.
const TABLE_LOAD: &str = "import(\"/console_table.js\")\n";
// chat::once_of ignores expired keys. Ship the renewal with each sender, not the page shell: an older tab
// may fetch the current module on its next press. Both inline and imported decisions use the same script.
const SEND_KEY: &str = r#"function sendKey(k){const n=Date.now();return n-k?.slice?.(0,13)<=3600000?k:n+""+Math.random()}"#;
static SEATS_MODULE: LazyLock<String> = LazyLock::new(|| shipped_js(&[SEND_KEY, include_str!("../assets/console_seats.js")]));
static DECIDE_MODULE: LazyLock<String> = LazyLock::new(|| shipped_js(&[SEND_KEY, include_str!("../assets/console_decide.js")]));
static CHAT_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_renew.js"), SEND_KEY, include_str!("../assets/console_chat.js"), BOX_PRESS]));
static DECIDE_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), SIGN_OUT_JS, &DECIDE_MODULE]));
static HOME_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_renew.js"), SIGN_OUT_JS, include_str!("../assets/console_homegrid.js")]));
/// What loads a page's parts, and an agent's opened row, is one file such a page asks for.
const PARTS_LOAD: &str = "import(\"/console_parts.js\")\n";
static ACTUATORS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_actuators.js")]));
static EXPERTS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_experts.js")]));
static MODELS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_models.js")]));

impl Console {
    /// Construct a validated `Console`, refusing startup if `console.tailnet_bind` is
    /// non-tailnet or paired with empty/non-tailnet `console.tailnet_peers`.
    pub fn try_new(
        state_root: PathBuf,
        settings: ConsoleSettings,
        write_token: Option<String>,
        authority: Arc<dyn OwnerAuthority>,
        writer: Arc<dyn DomainWrite>,
    ) -> Result<Self, String> {
        settings.validate_names()?;
        if !settings.lan_name.is_empty() && !authority.signs_in_owner() {
            return Err(format!(
                "console.lan_name {:?} is refused: owner sign-in is off, and on the LAN nothing else tells the owner \
                 from anyone else on the network",
                settings.lan_name
            ));
        }
        let tailnet = validate_tailnet_door(&settings.tailnet_bind, &settings.tailnet_peers)?;
        let token = match write_token {
            Some(tok) if !tok.is_empty() => tok,
            _ => crate::sessions::page_token(&state_root).map_err(|e| format!("failed to mint console write token: {e}"))?,
        };
        let store = BackingStore::new(state_root.clone(), ReadLimits::from_settings(&settings)).with_settings(settings.clone());
        let cache = Arc::new(PageCache::from_settings(&settings));
        let held = Arc::downgrade(&cache);
        fleetd_infra::heap::every_pass(move || held.upgrade().map(|cache| cache.sweep_idle()));
        let fills = Arc::new(FillPool::new(settings.fill_workers, settings.max_memo_entries));
        let metrics = Arc::new(PageMetrics::new(settings.timings_window));
        Ok(Self {
            windows: Arc::new(crate::sessions::windows::Windows::new(&state_root)), window_changes: Mutex::new(()), calls: Arc::default(), enrolment: Arc::default(),
            state_root, settings, write_token: token, tailnet, tailnet_name: String::new(), tls_down: std::sync::OnceLock::new(), owner_device: None, device_os: None, lan_bind: None, store, cache, fills, metrics,
            limiter: ConnectionLimiter::new(), authority, writer,
            chat: None, decisions: None, push: None, front_health: None, seat_walk: None,
            tasks: None, due_truth: None, task_health: None, child_census: None, roster_sources: None,
            live: crate::live::LiveSources::default(), board_cache: crate::live::BoardCache::default(), unread_cache: Arc::default(), voice_briefing_cache: Mutex::new(None),
            last_dots_gen: AtomicU64::new(0),
        }.with_board_cache(crate::live::BoardCache::default()))
    }

    /// The address actually bound by the optional LAN listener.
    pub fn with_lan_bind(mut self, ip: IpAddr) -> Self {
        if crate::listen::is_lan_ip(ip) { self.lan_bind = Some(normalize_ip(ip)); }
        self
    }

    /// The local node's MagicDNS name, discovered for the bound tailnet address at startup.
    pub fn with_tailnet_name(mut self, name: String) -> Self {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if self.tailnet.is_some() && crate::listen::validate_name("tailnet DNS name", &name, crate::listen::TAILNET_NAME_SUFFIX).is_ok() {
            self.tailnet_name = name;
        }
        self
    }

    /// Bind duty 9's store to the Chat page and its writes.
    pub fn with_chat(mut self, chat: Arc<ChatPage>) -> Self {
        self.chat = Some(chat);
        self
    }

    /// Bind the file-backed Decisions + Posture store to `/on-you` and its writes.
    pub fn with_decisions(mut self, decisions: Arc<DecisionStore>) -> Self {
        self.decisions = Some(decisions);
        self
    }

    pub fn with_push(mut self, push: Option<Arc<crate::push::PushHub>>) -> Self {
        self.push = push;
        self
    }

    /// Ask the tailnet what system a socket's device runs: its "shown" proves a notice kind only from a phone.
    pub fn with_device_os(mut self, lookup: DeviceOs) -> Self {
        self.device_os = Some(lookup);
        self
    }

    /// False whenever the answer is not known to be about this very device: then ntfy goes on.
    fn is_phone(&self, addr: SocketAddr, device: &OwnerDevice) -> bool {
        let peer = SocketAddr::new(normalize_ip(addr.ip()), addr.port());
        self.device_os.as_ref().and_then(|os| os(peer))
            .is_some_and(|(id, os)| device.binding.rsplit_once('/').is_some_and(|(_, own)| own == id) && crate::push::phone_os(&os))
    }

    /// Bind live in-memory front gauges to the Health page.
    pub fn with_front_health(mut self, health: Arc<dyn FrontHealth>) -> Self {
        self.front_health = Some(health);
        self
    }

    /// Bind the walk that states each seat on the seat-record pages (live: [`crate::seat_walk::LiveWalk`]).
    pub fn with_seat_walk(mut self, walk: Arc<dyn crate::seat_walk::SeatWalk>) -> Self {
        self.seat_walk = Some(walk);
        self
    }

    /// Bind the front's map index (duty 1's `fleet map` index) to `/map` and Home's Map tile (crate::map_page): the regions
    /// held `console.map_ttl_s`, a search answered inside `console.map_search_s`.
    pub fn with_map(mut self, index: Arc<fleetd_store::map_index::MapIndex>) -> Self {
        let reader = crate::map_page::MapReader::new(index, self.settings.map_ttl_s, self.settings.map_search_s);
        self.store = self.store.with_map(Arc::new(reader));
        self
    }

    pub fn with_tasks(mut self, tasks: crate::home_work::TaskRows) -> Self {
        self.tasks = Some(tasks);
        self
    }

    pub fn with_due_truth(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.due_truth = Some(rows);
        self
    }

    pub fn with_task_health(mut self, health: crate::home_work::TaskHealth) -> Self {
        self.task_health = Some(health);
        self
    }

    /// Bind duty 8's resident `follow.jsonl` fold (open rows) so `/plan` reads
    /// from the one warm task fold instead of re-streaming `follow.jsonl` from disk.
    pub fn with_follow_rows(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.store = self.store.with_follow_rows(rows);
        self
    }

    /// Bind `fleetd-front`'s `NotaryDuty` seat notary reader so `/signing`, `/seats` and `/health`
    /// serve real seat notary status and cards.
    pub fn with_signing_seats(mut self, reader: crate::backing::SigningSeats) -> Self {
        self.store = self.store.with_signing_seats(reader);
        self
    }

    /// Bind `fleetd-front`'s `NotaryDuty` single-entry reader so `/signing?entry=SEAT:SEQ` serves the signed entry.
    pub fn with_signing_entry(mut self, reader: crate::backing::SigningEntry) -> Self {
        self.store = self.store.with_signing_entry(reader);
        self
    }

    /// Bind a fresh in-process `fab capacity --json` reader (`fleetd-bones`'s `stack-fab` look) so
    /// `/nodes` and `/supply` reuse the resident's reading without spawning duplicate `fab` processes.
    pub fn with_fab_capacity(mut self, reader: crate::backing::FabCapacity) -> Self {
        self.store = self.store.with_fab_capacity(reader);
        self
    }

    /// Bind the live child-session census for `/team` and `/roster`.
    pub fn with_child_census(mut self, census: Arc<dyn crate::seat_walk::ChildCensus>) -> Self {
        self.child_census = Some(census);
        self
    }

    /// Bind live roster sensor sources (chat roster, autofold, hooks, skills, MCPs, lanes, mood, health) for `/roster` and `/team`.
    pub fn with_roster_sources(mut self, sources: Arc<crate::seat_walk::RosterSources>) -> Self {
        self.roster_sources = Some(sources);
        self
    }

    /// Bind the resident's live ops and settings product to the console's live pages (`work`, `settings`).
    pub fn with_live(mut self, live: crate::live::LiveSources) -> Self {
        self.live = live;
        self
    }

    /// Replace the console's capacity-board SWR cache (e.g. with a deterministic clock in tests).
    pub fn with_board_cache(mut self, board_cache: crate::live::BoardCache) -> Self {
        self.board_cache = board_cache;
        self
    }

    /// A page's data: live Chat, Health, Home, Work, Seats, Team, Roster, and bound resident readers, every other page from backing reads.
    fn read_data(&self, page: &Page, arg: &str, query: &Map<String, Value>) -> PageData {
        self.read_data_tracking(page, arg, query, None)
    }

    fn read_data_tracking(
        &self, page: &Page, arg: &str, query: &Map<String, Value>, inline_cold: Option<&std::cell::Cell<bool>>,
    ) -> PageData {
        // A stale held seat read is refilled off the request on the fill pool, as the "seats" page's own stale draw
        // is (`spawn_background_fill` for page "seats", key "seats").
        let refill = |claim: u64| {
            if let Some(seats) = crate::registry::page_by_key("seats") {
                self.spawn_background_fill(seats, "seats".to_owned(), claim, String::new(), Map::new());
            } else {
                self.cache.cancel_fill("seats", claim);
            }
        };
        let embed_refill = |key: &'static str, claim: u64, seats: Option<Held>| {
            submit_embed_fill(
                &self.fills, key, self.store.clone(), self.live.clone(), self.seat_walk.clone(),
                Arc::clone(&self.cache), Arc::clone(&self.metrics), seats, claim,
            );
        };
        read_page_data(
            &self.store, &self.settings,
            self.chat.as_deref(), self.decisions.as_deref(),
            self.front_health.as_deref(), &self.metrics,
            self.seat_walk.as_deref(), self.tasks.as_ref(), self.due_truth.as_ref(), self.task_health.as_ref(),
            self.child_census.as_deref(), self.roster_sources.as_deref(), &self.live,
            &self.cache, &embed_refill, Some(&refill), inline_cold,
            page, arg, query,
        )
    }

    pub fn board(&self, name: &str) -> Result<Value, String> {
        if name == "opens" {
            let now = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
            return crate::page_opens::read(&self.page_opens_path(), now, &crate::render::display_zone(&self.settings));
        }
        let page = match name {
            "health" => crate::registry::page_by_key(name).ok_or("the health page is not in the registry")?,
            _ => return Err(format!("no board is named {name}; it is health or opens")),
        };
        let held = self.cache.get(page.key, self.settings.effective_ttl_s(page.key, false)).map(|(data, _)| data);
        let mut data = held.unwrap_or_else(|| {
            let read = Held::from(self.read_data(page, "", &Map::new()));
            if self.settings.page_ttl_s(page.key) > 0.0 { self.cache.put(page.key.to_owned(), read.clone()); }
            read
        });
        data.facts.remove("status");
        serde_json::from_slice(&render_json_envelope(page, &data)).map_err(|e| format!("its JSON did not encode: {e}"))
    }

    /// Cached 15 s operational briefing snapshot for the fast voice front (stack top lines,
    /// capacity board load line, open owner directives, top P0 tasks).
    pub fn voice_briefing(&self) -> crate::voice_front::LiveBriefing {
        let now = std::time::Instant::now();
        {
            let guard = self.voice_briefing_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, ref cached)) = *guard {
                if now.saturating_duration_since(at) < crate::voice_front::BRIEFING_CACHE_TTL {
                    return cached.clone();
                }
            }
        }
        let stack_top = self
            .live
            .op
            .as_ref()
            .and_then(|op| {
                let mut req = Map::new();
                req.insert("words".into(), serde_json::json!(["fleet", "q", "stack"]));
                op(fleetd_infra::duty::WORDS_OP, req).ok()
            })
            .and_then(|v| v.get("stdout").and_then(Value::as_str).map(crate::voice_front::summarize_stack_output))
            .unwrap_or_default();
        let capacity_load = self
            .live
            .op
            .as_ref()
            .and_then(|op| self.board_cache.get_or_refresh(op, 60.0).ok())
            .map(|b| crate::voice_front::summarize_capacity_board(&b.doc))
            .unwrap_or_default();
        let open_directives = self
            .decisions
            .as_ref()
            .map(|d| crate::voice_front::summarize_open_directives(&d.web_queue()))
            .unwrap_or_default();
        let top_p0_tasks = self
            .tasks
            .as_ref()
            .and_then(|read| read().ok())
            .map(|rows| crate::voice_front::summarize_p0_tasks(&rows))
            .unwrap_or_default();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let landings = crate::voice_front::summarize_landings(
            crate::engine_lands::read(&self.store.global_dir())
                .map(|all| all.into_iter().map(|p| (p.name, p.said.landed.clone())).collect())
                .map_err(|(_, why)| why),
            now_ms,
        );
        let project_headlines = self.chat.as_ref().map(|chat| crate::said::headlines(chat.chat_store())).unwrap_or_default();
        let waiting = self.decisions.as_ref().and_then(|d| d.waiting_titles(&self.settings).ok()).map(|all| all.into_iter().map(|(question, title, _)| (question, title)).collect());
        let fresh = crate::voice_front::LiveBriefing {
            waiting,
            landings,
            stack_top,
            capacity_load,
            open_directives,
            top_p0_tasks,
            project_headlines,
        };
        let mut guard = self.voice_briefing_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((std::time::Instant::now(), fresh.clone()));
        fresh
    }

    /// In-process console readers handed to `ChatPage::bind_voice_lookups` for fast `@look` queries.
    pub fn voice_lookups(&self) -> crate::voice_lookups::VoiceLookups {
        let store = self.store.clone();
        crate::voice_lookups::VoiceLookups {
            tasks: self.tasks.clone(),
            named: None, // the front binds it beside the open rows
            statuses: Some(Arc::new(move |seats: &[(&str, &str, &str)]| store.statuses(seats))),
            replaced_alive: None,
            agents: Some(Arc::new({ let cache = Arc::clone(&self.cache); move || cache.held("seats").map(|(held, age_s)| (crate::pages_people_trace::seen(&held), age_s)) })),
        }
    }

    /// Every seat's signs as the Agents page draws them, for the dots pass (`fleetd_seats::seatdots`):
    /// the SAME whole read ([`read_seats_unified`]) that `/seats` and [`Self::seat_check`] read.
    ///
    /// Waits for any in-flight warm/SWR `"seats"` fill (such as [`Self::warm_on_start`] right after
    /// startup) instead of competing with it, and reuses a fresh live cached read newer than the last
    /// generation this watcher saw (never a prior front's `kept_at` snapshot, and never re-serving
    /// its own pre-remedy read on an immediate post-remedy re-check).
    pub fn seat_dots(&self) -> Result<Vec<fleetd_seats::seatdots::SeatDots>, String> {
        let data = self.read_seats_for_dots()?;
        crate::seat_card::dots_of(&data)
    }

    fn format_since_hh_mm(&self, at: SystemTime) -> String {
        let Some(ts) = UtcTimestamp::from_system_time(at) else {
            return "unknown".to_owned();
        };
        let t = ts.unix_parts().0;
        let zone = crate::render::display_zone(&self.settings);
        let minute = t.saturating_add(zone.offset_at(t)).rem_euclid(86_400) / 60;
        format!("{:02}:{:02}", minute / 60, minute % 60)
    }

    fn read_seats_for_dots(&self) -> Result<Held, String> {
        let prev_gen = self.last_dots_gen.load(Ordering::Acquire);
        let deadline = Instant::now() + self.settings.read_timeout();
        let hung = |since: SystemTime| format!("not read, the page read hangs since {}", self.format_since_hh_mm(since));
        loop {
            self.cache
                .wait_inflight("seats", deadline.saturating_duration_since(Instant::now()))
                .map_err(hung)?;
            match self
                .cache
                .lookup_cold_until("seats", self.settings.seats_ttl_s, false, true, Some(deadline))
                .map_err(hung)?
            {
                ColdLookup::Fresh(held, gen)
                    if !held.facts.contains_key("kept_at") && gen != prev_gen =>
                {
                    self.last_dots_gen.store(gen, Ordering::Release);
                    return Ok(held);
                }
                ColdLookup::Fresh(_, _) => {
                    let fresh = Held::from(read_seats_unified(
                        &self.store,
                        self.seat_walk.as_deref(),
                        self.child_census.as_deref(),
                        self.roster_sources.as_deref(),
                    ));
                    let gen = self.cache.put("seats".into(), fresh.clone());
                    self.last_dots_gen.store(gen, Ordering::Release);
                    return Ok(fresh);
                }
                ColdLookup::Stale { claim: Some(claim), .. } => {
                    let mut guard = FillClaimGuard {
                        cache: Arc::clone(&self.cache),
                        key: "seats".to_owned(),
                        claim,
                        armed: true,
                    };
                    let fresh = Held::from(read_seats_unified(
                        &self.store,
                        self.seat_walk.as_deref(),
                        self.child_census.as_deref(),
                        self.roster_sources.as_deref(),
                    ));
                    let hidden = self.cache.has_hidden("seats").then(|| hide_unsigned(&fresh));
                    let gen = self
                        .cache
                        .finish_fill_with_hidden_gen("seats".to_owned(), claim, fresh.clone(), hidden)
                        .unwrap_or(0);
                    guard.armed = false;
                    if gen != 0 {
                        self.last_dots_gen.store(gen, Ordering::Release);
                    }
                    return Ok(fresh);
                }
                ColdLookup::Stale { claim: None, .. } => continue,
                ColdLookup::Lead(guard) => {
                    let fresh = Held::from(read_seats_unified(
                        &self.store,
                        self.seat_walk.as_deref(),
                        self.child_census.as_deref(),
                        self.roster_sources.as_deref(),
                    ));
                    let gen = guard.commit(fresh.clone());
                    if gen != 0 {
                        self.last_dots_gen.store(gen, Ordering::Release);
                    }
                    return Ok(fresh);
                }
                ColdLookup::Miss => {
                    return Ok(Held::from(read_seats_unified(
                        &self.store,
                        self.seat_walk.as_deref(),
                        self.child_census.as_deref(),
                        self.roster_sources.as_deref(),
                    )));
                }
            }
        }
    }

    pub fn seat_check(&self, seat: &str) -> serde_json::Value {
        let Some(page) = page_by_key("seats") else {
            return serde_json::json!({"state": "unknown", "why": "the seats page is not registered"});
        };
        let mut data = self.read_data(page, "", &Map::new());
        crate::signed::hide_said(&mut data);
        if seat.is_empty() {
            if data.state != "ok" {
                let why = data.sources.iter().find_map(|s| s.why.clone()).unwrap_or_else(|| "not read".to_owned());
                let state = if data.state.is_empty() { "unread".to_owned() } else { data.state.clone() };
                return serde_json::json!({"state": state, "why": why});
            }
            let seats: Vec<serde_json::Value> = data
                .facts
                .get("records")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("seat").and_then(Value::as_str))
                .map(|name| crate::roster::seat_check_doc(&data, name))
                .collect();
            return serde_json::json!({"state": "ok", "seats": seats});
        }
        crate::roster::seat_check_doc(&data, seat)
    }

    /// How this install's `console.write_routes` differs from the list the release ships.
    fn route_gap(&self) -> String {
        let (routes, shipped) = (&self.settings.write_routes, crate::registry::default_write_routes());
        let list = |what: &str, some: Vec<&str>| if some.is_empty() { String::new() } else { format!(" It {what} {}.", some.join(", ")) };
        format!(
            "console.write_routes is not the list this release ships.{}{}",
            list("lacks", shipped.difference(routes).map(String::as_str).collect()), list("adds", routes.difference(shipped).map(String::as_str).collect()),
        )
    }

    /// Why a page draws its signed-in owner no presses here, and what to do.
    fn no_door(&self, listener: ListenerKind) -> String {
        if listener == ListenerKind::Loopback {
            return "console.write_routes is empty, so this console only reads. Ask an agent to set it back to the default.".to_owned();
        }
        format!("{} Ask an agent to set it back to the default, or press them on the hub.", self.route_gap())
    }

    /// Which of the Agents page's buttons its signed-in owner lacks here, why, and what to do; None when he has them all.
    fn missing_buttons(&self, listener: ListenerKind, door: bool) -> Option<String> {
        let routes = &self.settings.write_routes;
        let mut said = Vec::new();
        if !door {
            said.push(format!("Rest, Wake and Relaunch are missing here: {}", self.no_door(listener)));
        }
        if !routes.contains("/api/owner/dm") {
            said.push("Message is missing here: console.write_routes lacks /api/owner/dm. Ask an agent to add it back.".to_owned());
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    /// `fleet seat land-rate <seat>`'s reader: the seat's land share over the window, from the ledger Landed reads
    /// ([`crate::land_share::seat_doc`]), the same share the seat card draws. Bound into duty 2 by the front, as
    /// [`Self::seat_check`] is.
    pub fn seat_land_share(&self, seat: &str) -> serde_json::Value {
        crate::land_share::seat_doc(&self.store, seat)
    }

    pub fn settings(&self) -> &ConsoleSettings {
        &self.settings
    }

    pub fn state_root(&self) -> &PathBuf {
        &self.state_root
    }

    pub fn write_token(&self) -> &str {
        &self.write_token
    }

    pub(super) fn hub_https_base(&self) -> Option<String> {
        (self.settings.tls && self.settings.tls_port != 0 && self.tls_down.get().is_none() && !self.tailnet_name.is_empty())
            .then(|| {
                let outside = self.settings.tls_outside_port;
                crate::listen::https_base(&self.tailnet_name, if outside == 0 { self.settings.tls_port } else { outside })
            })
    }

    /// Why [`Self::hub_https_base`] is None, in a few plain words for the plaintext tailnet page.
    fn https_off(&self) -> &'static str {
        match self.tls_down.get() {
            Some(why) => why,
            None if self.settings.tls_cert.is_empty() => "this machine has no certificate set up",
            None if !self.settings.tls || self.settings.tls_port == 0 => "it is not switched on for this machine",
            None => "this machine's tailnet name is not known",
        }
    }

    /// Record that the TLS listener did not start, and why in a few plain words: no page then names an https address
    /// nothing answers, and the plaintext tailnet page says why. The first reason stands; a restart starts over.
    pub fn note_tls_down(&self, why: &'static str) {
        let _ = self.tls_down.set(why);
    }

    pub fn tailnet_door(&self) -> Option<&TailnetDoor> {
        self.tailnet.as_ref()
    }

    pub fn cache(&self) -> &Arc<PageCache> {
        &self.cache
    }

    pub fn metrics(&self) -> &Arc<PageMetrics> {
        &self.metrics
    }

    pub fn limiter(&self) -> &Arc<ConnectionLimiter> {
        &self.limiter
    }

    /// Bind the estate's `_global` directory so backing readers resolve `<global>/*` when `state_root` is a front directory.
    pub fn with_global_root(mut self, global: PathBuf) -> Self {
        self.store = self.store.with_global_root(global);
        self
    }

    /// Answer one bounded HTTP/1.1 request on an already accepted stream.
    pub fn handle_stream<S: Read + Write>(
        &self,
        stream: &mut S,
        peer: IpAddr,
        listener: ListenerKind,
    ) -> io::Result<()> {
        self.handle_peer(stream, SocketAddr::new(peer, 0), listener)
    }

    /// Only the accepted TCP peer is supplied by the listener. No forwarded headers.
    pub fn handle_peer<S: Read + Write>(&self, stream: &mut S, addr: SocketAddr, listener: ListenerKind) -> io::Result<()> {
        self.serve_peer(stream, addr, listener, &AtomicBool::new(false), self.settings.port)
    }

    /// As [`Self::handle_peer`], for a listener that raises `closing` when it stops: an open stream ends then, so a restart never waits out `console.stream_hold_s` for a page somebody left open.
    pub(crate) fn serve_peer<S: Read + Write>(&self, stream: &mut S, addr: SocketAddr, listener: ListenerKind, closing: &AtomicBool, serving_port: u16) -> io::Result<()> {
        let Some(_conn_guard) = self
            .limiter
            .try_admit_connection(self.settings.max_connections)
        else {
            let _ = read_http_head(stream, self.settings.max_header_bytes);
            return write_http_response(
                stream,
                HttpResponse::plain(503, "too many connections"),
                false,
            );
        };
        match read_http_head(stream, self.settings.max_header_bytes)? {
            HeadRead::Head { head, leftover } => {
                let outcome = {
                    let mut body_stream = io::Cursor::new(leftover).chain(&mut *stream);
                    self.dispatch(&head, &mut body_stream, addr, listener, serving_port)
                };
                match outcome {
                    Dispatch::Response(resp) => write_http_response(
                        stream,
                        resp,
                        matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls),
                    ),
                    Dispatch::Sse {
                        of: (room, said),
                        head_only,
                        max_events,
                        call,
                    } => self.serve_sse(stream, (&room, said), head_only, max_events, closing, call.as_ref()),
                }
            }
            HeadRead::TooLarge => {
                drain_bounded(stream, self.settings.max_header_bytes);
                write_http_response(
                    stream,
                    HttpResponse::plain(431, "request too large"),
                    false,
                )
            }
            HeadRead::Bad => {
                write_http_response(stream, HttpResponse::plain(400, "bad request"), false)
            }
        }
    }

    fn dispatch<S: Read>(
        &self,
        head: &[u8],
        body_stream: &mut S,
        addr: SocketAddr,
        listener: ListenerKind,
        serving_port: u16,
    ) -> Dispatch {
        let peer = normalize_ip(addr.ip());
        let request = match parse_http_request(head) {
            Ok(req) => req,
            Err(()) => return Dispatch::Response(HttpResponse::plain(400, "bad request")),
        };
        if request.header("transfer-encoding").is_some() {
            drain_bounded(body_stream, self.settings.max_request_bytes);
            return Dispatch::Response(HttpResponse::plain(
                400,
                "transfer-encoding is not supported",
            ));
        }
        if !self.admitted(addr, listener, &request, serving_port) {
            drain_content_length(body_stream, &request, self.settings.max_request_bytes);
            return Dispatch::Response(HttpResponse::plain(
                403,
                refusal_for_listener(listener, peer, self.tailnet.as_ref()),
            ));
        }
        let Some(target) = parse_target(&request.target) else {
            return Dispatch::Response(HttpResponse::plain(400, "bad request"));
        };
        if listener == ListenerKind::Lan {
            if let Some(refused) = self.lan_gate(&target, &request, body_stream) {
                return Dispatch::Response(refused);
            }
        }
        let remote = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
            && self.owner_device.is_some()
            && (!self.settings.owner_logins.is_empty()
                || !self.settings.write_routes.is_empty());
        // Assets and fragments never carry controls. Keep them read-only and
        // off the identity pool, even when the browser sends its session cookie.
        let ancillary = matches!(request.method.as_str(), "GET" | "HEAD")
            && (matches!(target.path.as_str(), "/console_homegrid.css" | "/console_homegrid.js" | "/console_windows.js" | "/console_decide.js" | "/console_seats.js" | "/console_box.js" | "/console_find.js" | "/console_press.js" | "/console_table.js" | "/console_parts.js" | "/console_voice.js" | "/console_call.js" | "/console_voice.css" | "/console_voice_silero.js" | "/console_voice_silero.bin"
                | "/sw.js" | "/console_push.js" | "/manifest.webmanifest" | "/icon-192.png" | "/icon-512.png")
                || target.query.contains_key("part"));
        let matched = if remote && !ancillary && addr.port() != 0 && !self.drawn_on_hub(listener, peer)
            && self.authority.signs_in_owner() && !self.settings.write_routes.is_empty()
        {
            self.lookup_device(SocketAddr::new(peer, addr.port()))
        } else { None };
        let (device, missing_worker, unidentified) = match matched {
            Some(DeviceMatch::Verified(device)) => (Some(device), None, None),
            Some(DeviceMatch::MissingWorker(worker)) if request.method == "GET" => (None, Some(worker), None),
            Some(DeviceMatch::Unidentified(why)) if request.method == "GET" => (None, None, Some(why)),
            _ => (None, None, None),
        };
        if request.method == "POST" {
            if target.path.starts_with("/api/window/") || request.header("x-fleet-window").is_some() {
                return Dispatch::Response(self.window_post(&target.path, &request, body_stream, addr, listener, device.as_ref()));
            }
            if remote && target.path == device::SIGN_IN {
                drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                return Dispatch::Response(self.device_page(&request, device.as_ref(), listener));
            }
            let inline = self.settings.write_routes.contains(&target.path)
                && (!remote || crate::registry::default_write_routes().contains(&target.path));
            // The hub's own address presses every form its pages hold, behind write_refusal like every write there. Sign-out
            // stays on the door that owns that session, and a console set to read only (no write routes) admits none.
            let control = if remote {
                device::control_post(&target.path)
                    && (target.path == device::SIGN_OUT || self.default_inline_policy() || self.settings.write_routes.contains(&target.path))
            } else {
                device::hub_post(&target.path) && !self.settings.write_routes.is_empty()
            };
            if (listener == ListenerKind::Loopback || remote) && (inline || control) {
                let renewal = if remote {
                    if target.path == crate::push::PATH {
                        if !device.as_ref().is_some_and(|d| self.device_write_no_renew(&request, d, listener)) {
                            drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                            return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in on an enrolled owner device and reload."})));
                        }
                        None
                    } else {
                        let Some(cookie) = device.as_ref().and_then(|d| self.device_write(&request, d, listener)) else {
                            drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                            return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in on an enrolled owner device and reload."})));
                        };
                        Some(cookie)
                    }
                } else {
                    if let Some(why) = self.write_refusal(&request, peer) {
                        drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                        return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":why,"code":"not_the_owners_page"})));
                    }
                    None
                };
                let mut response = self.answer_write(&target.path, &request, body_stream, addr, device.as_ref(), listener);
                if let Some(cookie) = renewal.filter(|_| target.path != device::SIGN_OUT) {
                    response.extra_headers.push_str(&format!(
                        "Set-Cookie: {}\r\n",
                        cookie_for_listener(&cookie, listener)
                    ));
                }
                return Dispatch::Response(response);
            }
            drain_content_length(body_stream, &request, self.settings.max_request_bytes);
            return Dispatch::Response(method_not_allowed_405());
        }
        if request.method != "GET" && request.method != "HEAD" {
            return Dispatch::Response(method_not_allowed_405());
        }
        if remote && request.method == "GET" && device::control_get(&target.path) {
            return Dispatch::Response(self.controls_response(&target, &request, device.as_ref(), listener));
        }
        if let Some(location) = self.canonical_redirect(&request, listener, peer) {
            return Dispatch::Response(HttpResponse {
                status: 302,
                content_type: "text/plain; charset=utf-8".into(),
                body: b"Use the canonical loopback sign-in address.\n".to_vec(),
                extra_headers: format!("Location: {location}\r\n"),
                head_only: request.method == "HEAD",
            });
        }
        if listener == ListenerKind::Loopback && is_loopback_peer(peer) {
            if let Some(walk) = request.header(WALK_HEADER) {
                self.metrics.note_walk(walk);
            }
        }
        self.answer_page(&target, &request, peer, listener, device.as_ref(), missing_worker.as_deref(), unidentified)
    }

    #[allow(clippy::too_many_arguments)]
    fn answer_page(
        &self,
        target: &Target,
        request: &HttpRequest,
        peer: IpAddr,
        listener: ListenerKind,
        device: Option<&OwnerDevice>,
        missing_worker: Option<&str>,
        unidentified: Option<&str>,
    ) -> Dispatch {
        if target.path == "/console_homegrid.css" {
            return Dispatch::Response(HttpResponse {
                status: 200,
                content_type: "text/css; charset=utf-8".into(),
                body: HOMEGRID_CSS.to_vec(),
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        }
        if target.path == "/console_voice.css" {
            return Dispatch::Response(HttpResponse {
                status: 200,
                content_type: "text/css; charset=utf-8".into(),
                body: VOICE_CSS.to_vec(),
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        }
        let asset: Option<(&[u8], &str, &str)> = match target.path.as_str() {
            "/console_homegrid.js" => Some((HOMEGRID_JS, "text/javascript; charset=utf-8", "")),
            "/console_windows.js" => Some((include_bytes!("../assets/console_windows.js"), "text/javascript; charset=utf-8", "")),
            "/console_decide.js" => Some((DECIDE_MODULE.as_bytes(), "text/javascript; charset=utf-8", "")),
            "/console_seats.js" => Some((SEATS_MODULE.as_bytes(), "text/javascript; charset=utf-8", "")),
            "/console_box.js" => Some((include_bytes!("../assets/console_box.js"), "text/javascript; charset=utf-8", "")),
            "/console_find.js" => Some((include_bytes!("../assets/console_find.js"), "text/javascript; charset=utf-8", "")),
            "/console_press.js" => Some((include_bytes!("../assets/console_press.js"), "text/javascript; charset=utf-8", "")),
            "/console_parts.js" => Some((include_bytes!("../assets/console_parts.js"), "text/javascript; charset=utf-8", "")),
            "/console_table.js" => Some((include_bytes!("../assets/console_table.js"), "text/javascript; charset=utf-8", "")),
            "/console_voice.js" => Some((include_bytes!("../assets/console_voice.js"), "text/javascript; charset=utf-8", "")),
            "/console_call.js" => Some((include_bytes!("../assets/console_call.js"), "text/javascript; charset=utf-8", "")),
            "/console_voice_silero.js" => Some((include_bytes!("../assets/console_voice_silero.js"), "text/javascript; charset=utf-8", "")),
            // The speech net's weights: the page asks for them by their version (?v=), so a phone keeps them.
            "/console_voice_silero.bin" => Some((include_bytes!("../assets/console_voice_silero.bin"), "application/octet-stream", "Cache-Control: private, max-age=31536000, immutable\r\n")),
            "/console_push.js" => Some((PUSH_SCRIPT.as_bytes(), "text/javascript; charset=utf-8", "")),
            "/sw.js" => Some((include_bytes!("../assets/console_sw.js"), "text/javascript; charset=utf-8", "Cache-Control: no-cache\r\n")),
            "/manifest.webmanifest" => Some((include_bytes!("../assets/manifest.webmanifest"), "application/manifest+json", "")),
            "/icon-192.png" => Some((include_bytes!("../assets/icon-192.png"), "image/png", "")),
            "/icon-512.png" => Some((include_bytes!("../assets/icon-512.png"), "image/png", "")),
            _ => None,
        };
        if let Some((asset, content_type, extra)) = asset {
            return Dispatch::Response(HttpResponse {
                status: 200,
                content_type: content_type.into(),
                body: asset.to_vec(),
                extra_headers: extra.to_owned(),
                head_only: request.method == "HEAD",
            });
        }
        if target.path.starts_with("/api") {
            return Dispatch::Response(HttpResponse::plain(404, "no such page"));
        }
        let is_json = target.query.get("format").and_then(Value::as_str) == Some("json");
        let renewal = device.and_then(|d| self.device_cookie(request, d));
        let on_hub = self.drawn_on_hub(listener, peer);
        let limited = on_hub && request.header("x-fleet-window").is_some();
        let owner_ok = !limited && (renewal.is_some() || self.owner_can_act(
            listener, peer, &cookie_value(request.header("cookie"), "fleet_owner"),
        ));
        // Only HTML gets a request-specific projection. JSON, parts and held
        // data never share controls between an owner, a reader and a window.
        let window = if limited && !is_json && !target.query.contains_key("part") {
            self.active_window(request).filter(|w| w.kind == WindowKind::Tab || self.call_reads(target))
        } else { None };
        let call = window.as_ref().filter(|w| w.kind == WindowKind::Call);
        // Who may read what the agents say and work on, on every address below: whoever may answer on On you, on his device
        // or in a window he approved, and the owner on the LAN, where lan_gate lets nobody else in.
        let signed_in = owner_ok || window.is_some() || listener == ListenerKind::Lan;
        // /node-history is no PAGES row: it leads to /nodes and serves the history document (crate::node_history).
        if target.path == crate::node_history::DATA_PATH && !signed_in { return Dispatch::Response(crate::signed::refusal()); }
        if let Some(resp) = crate::node_history::serve(&target.path, &target.query, &self.settings, request.method == "HEAD") {
            return Dispatch::Response(resp);
        }
        // A picture of a chat, for whoever may read the chats' words.
        if let Some(name) = target.path.strip_prefix(crate::chat_image::PATH) {
            if !signed_in || call.is_some() { return Dispatch::Response(crate::signed::refusal()); }
            return Dispatch::Response(match self.chat.as_ref().map_or(Ok(None), |chat| chat.picture(name)) {
                Ok(Some((body, kind))) => HttpResponse {
                    status: 200, content_type: kind.into(), body, head_only: request.method == "HEAD",
                    extra_headers: "X-Content-Type-Options: nosniff\r\n".into(),
                },
                Ok(None) => HttpResponse::plain(404, "this picture is no longer kept"),
                Err(e) => HttpResponse::plain(503, &format!("the picture did not read: {e}")),
            });
        }
        let first = target.path.trim_start_matches('/').split('/').next().unwrap_or("");
        let key = if first.is_empty() { "home" } else { first };
        if let Some(loc) = (!is_json).then(|| moved_to(key, &target.query)).flatten() {
            return Dispatch::Response(HttpResponse {
                status: 302,
                content_type: "text/plain; charset=utf-8".into(),
                body: format!("Redirecting to {loc}\n").into_bytes(),
                extra_headers: format!("Location: {loc}\r\n"),
                head_only: request.method == "HEAD",
            });
        }
        let Some(page) = crate::registry::served_page(key) else {
            let main = r#"<h1>There is no page here</h1><p><a href="/">Home</a> · <a href="/map">Find</a></p>"#;
            return Dispatch::Response(HttpResponse {
                status: 404,
                content_type: "text/html; charset=utf-8".into(),
                body: crate::render::door_shell("No page", "", main).into_bytes(),
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        };
        let arg = target
            .path
            .trim_start_matches('/')
            .split_once('/')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
        if is_json && !signed_in && page.key != crate::signed::PROBE { return Dispatch::Response(crate::signed::refusal()); }
        // Chat streams an opened room, never the list.
        if page.supports_stream
            && target.query.get("stream").and_then(Value::as_str) == Some("1")
            && !arg.is_empty()
        {
            // When a seat or a private lane moves tells who is talking.
            if !signed_in { return Dispatch::Response(crate::signed::refusal()); }
            let max_events = target
                .query
                .get("max_events")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok());
            return Dispatch::Sse {
                // An agent's lane also moves when the agent speaks in its own session; that is told to whom its words are drawn.
                of: (arg, target.query.get("said").and_then(Value::as_str).and_then(|n| n.parse().ok()).filter(|_| owner_ok || (window.is_some() && call.is_none()))),
                head_only: request.method == "HEAD",
                max_events,
                call: call.and_then(|w| self.call_gate(&w.id)),
            };
        }

        let gauge = listener == ListenerKind::Loopback
            && is_loopback_peer(peer)
            && request.header(GAUGE_HEADER) == Some("1");
        let began = Instant::now();
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let cpu_mark = fleetd_infra::time::thread_cpu();
        let window_write = window.is_some() && match page.key {
            "chat" => self.chat.is_some() && self.settings.write_routes.contains(if call.is_some() { "/api/owner/dm" } else { "/api/owner/chat" }),
            "on-you" => self.decisions.is_some() && self.settings.write_routes.contains("/api/decisions/verdict"),
            _ => false,
        };
        let read_only = !owner_ok && !window_write;
        // A map search reads the store, the tasks, the journals, the chat and the transcripts, so whether a word is found
        // already tells: without a session none runs.
        let mut target = std::borrow::Cow::Borrowed(target);
        // A page draws his home as "~" (crate::home_path), so a path may come back so. The map's own names begin so already.
        let home = self.store.user_home();
        if let Some(home) = home.as_ref().and_then(|h| h.to_str()).filter(|_| page.key != "map" && target.query.values().any(|v| v.as_str().is_some_and(|s| s.starts_with("~/")))) {
            for v in target.to_mut().query.values_mut() {
                if let Some(rest) = v.as_str().and_then(|s| s.strip_prefix('~')).filter(|rest| rest.starts_with('/')) { *v = Value::from(format!("{home}{rest}")); }
            }
        }
        let own = home.as_deref().and_then(crate::home_path::login);
        let shown = |html: String| crate::home_path::drawn(html, own, !signed_in);
        // Signed in, Chat opens on the agents he talks to (ChatPage::his_agents orders them); signed out, on the rooms.
        if page.key == "chat" && signed_in && call.is_none() && !is_json { target.to_mut().query.insert("his".into(), Value::from("1")); }
        let unsearched = page.key == "map" && !signed_in && target.to_mut().query.remove("q").is_some();

        // Handle `?part=<name>` (e.g. `/signing?part=receipts`), always fresh & uncached.
        if let Some(part) = target.query.get("part").and_then(Value::as_str) {
            if page.parts.contains(&part) {
                let mut data = self.read_part(page, part);
                if !signed_in && is_json { crate::signed::probe(&mut data, own); } else if !signed_in { crate::signed::hide(&mut data); }
                if read_only {
                    make_read_only(&mut data);
                }
                let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
                let read_key = format!("{}.{part}", page.key);
                self.metrics.note_page_wall(&read_key, spent_ms, Some(0.0), gauge, false);
                self.metrics
                    .note_page_read(&read_key, fleetd_infra::proc::thread_read_delta(read_mark));
                if is_json {
                    return Dispatch::Response(HttpResponse {
                        status: 200,
                        content_type: "application/json; charset=utf-8".into(),
                        body: render_json_envelope(page, &data),
                        extra_headers: String::new(),
                        head_only: request.method == "HEAD",
                    });
                }
                let html = shown(render_part_html(page, part, &data, &self.settings));
                return Dispatch::Response(HttpResponse {
                    status: 200,
                    content_type: "text/html; charset=utf-8".into(),
                    body: html.into_bytes(),
                    extra_headers: String::new(),
                    head_only: request.method == "HEAD",
                });
            }
        }

        let ttl_s = self.settings.effective_ttl_s(page.key, gauge);
        let asked = held_query(page, &target.query);
        let cache_key = page_cache_key(page, &arg, &asked);
        let signing_fresh = page.key == "signing"
            && (target.query.contains_key("entry") || target.query.contains_key("land"));
        let held = ttl_s > 0.0 && !(is_json && page.key == "chat") && !signing_fresh;
        let built_at = UtcTimestamp::now();
        let mut looked_ms = 0;
        if held && page.key == "landed" { self.seed_landed(); }
        let (mut data, mut gen, read_at, from_hold, cold_fill) = if held {
            // A new install's first visit (`skip_empty = !gauge`): a held read that found nothing is re-read on
            // visit, and concurrent cold misses coalesce atomically across read_data -> PageCache::put.
            let moved = |facts: &Map<String, Value>| page.key == "chat" && self.chat.as_ref().is_some_and(|c| c.moved(facts, &arg));
            let looked = match self.cache.lookup_cold(&cache_key, ttl_s, !gauge && !matches!(page.key, "landed" | "home"), !is_json) {
                ColdLookup::Fresh(cached, _) if moved(&cached.facts) => ColdLookup::Miss,
                ColdLookup::Stale { data: cached, claim, .. } if moved(&cached.facts) => {
                    if let Some(claim) = claim { self.cache.cancel_fill(&cache_key, claim); }
                    ColdLookup::Miss
                }
                kept => kept,
            };
            looked_ms = began.elapsed().as_millis();
            match looked {
                ColdLookup::Fresh(cached, gen) => {
                    let at = self.cache.read_at(&cache_key);
                    (cached, gen, at, true, false)
                }
                ColdLookup::Stale { data: cached, generation, claim } => {
                    let at = self.cache.read_at(&cache_key);
                    if let Some(claim) = claim {
                        self.spawn_background_fill(page, cache_key.clone(), claim, arg.clone(), asked.into_owned());
                    }
                    (cached, generation, at, true, false)
                }
                ColdLookup::Lead(guard) => {
                    let inline_cold = std::cell::Cell::new(false);
                    let fresh = Held::from(self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)));
                    let gen = guard.commit(fresh.clone());
                    (fresh, gen, built_at, false, true)
                }
                ColdLookup::Miss => {
                    let inline_cold = std::cell::Cell::new(false);
                    let fresh = Held::from(self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)));
                    let gen = if !is_json { self.cache.put(cache_key.clone(), fresh.clone()) } else { 0 };
                    (fresh, gen, built_at, false, true)
                }
            }
        } else {
            let inline_cold = std::cell::Cell::new(false);
            let data = self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)).into();
            (data, 0, None, false, inline_cold.get())
        };
        // Keep the expensive backing reads under the page TTL, never the board or its age.
        // As on Home, enrich each draw after the hold and do not reuse a previous JSON encoding.
        if page.key == "capacity" || (self.live.op.is_some() && matches!(page.key, "quota" | "plan")) {
            let board_ttl = self.settings.effective_ttl_s("seats", gauge);
            let base = data.into_inner();
            data = match page.key {
                "quota" => crate::live::quota(base, &self.live, &self.board_cache, board_ttl),
                "capacity" => crate::live::capacity(base, &self.live, &self.board_cache, board_ttl, &self.store.global_dir(), &self.settings),
                _ => crate::live::plan(base, &self.live, &self.board_cache, board_ttl),
            }
            .into();
            gen = 0;
        }
        if page.key == "work" && !is_json && target.query.get("tab").and_then(Value::as_str) == Some("take") {
            // The "Who can take it" tab draws what /plan?format=json answers, read only when he opens the tab.
            if let Some(plan) = crate::registry::served_page("plan") {
                let ttl = self.settings.effective_ttl_s("seats", gauge);
                // Its tasks are Work's own, so both tabs count the same ones; the board then names who could start each.
                let mut base = self.read_data(plan, "", &Map::new());
                if self.live.op.is_some() && data.state == "ok" {
                    if let (Some(tasks), Some(plan_doc)) = (crate::work_page::open_rows_opt(&data), base.facts.get_mut("document")) {
                        crate::work_page::reconcile_plan_items(plan_doc, tasks);
                    }
                }
                let read = crate::live::plan(base, &self.live, &self.board_cache, ttl);
                let why = read.sources.iter().find_map(|s| s.why.clone());
                let doc = read.facts.get("document").filter(|_| read.state == "ok").cloned();
                if doc.is_some() || data.state != "unknown" {
                    data.facts.insert("plan".into(), doc.unwrap_or_else(|| serde_json::json!({"state": "unread", "why": why})));
                    gen = 0;
                }
            }
        }
        let mut home = (page.key == "home").then(|| HomeDraw { began, cpu: cpu_mark, laps: vec![(if from_hold { "looked up, held" } else { "looked up, not held" }, looked_ms)] });
        let mut lap = |part| if let Some(home) = home.as_mut() { home.lap(part) };
        lap("the held page or its read");
        if page.key == "home" {
            // A held Home still reads its fresh tiles on this draw (home_work::fresh_tiles), and every draw folds its pools
            // by the board as it stands, never waiting for it, so no encoding of it is reused.
            let board = self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", gauge));
            lap("board");
            data = crate::home_work::refresh_held_home(data.into_inner(), &self.store, &self.settings, self.chat.as_deref(), self.decisions.as_deref(), &self.cache, board, from_hold).into();
            lap("own tiles and supply");
            gen = 0;
        }

        if !signed_in && is_json {
            crate::signed::probe(&mut data, own);
            gen = 0;
        } else if !signed_in {
            data = self.cache.hidden_for(&cache_key, gen, &data, hide_unsigned);
            if unsearched && data.facts.get("document").is_some_and(Value::is_object) {
                if let Some(Value::Object(map)) = data.facts.get_mut("document") {
                    map.insert("search".into(), serde_json::json!({"error": "Sign in to search: the map also reads chat, transcripts and tasks."}));
                }
            }
        }
        if read_only {
            // An HTML draw reads an absent `write` as no, so a held read with no control in it is drawn as it is, uncopied.
            if is_json || ["write", "reacts", "names", "answers"].iter().any(|k| data.facts.contains_key(*k)) { make_read_only(&mut data); }
        } else if let (Some(chat), "chat") = (&self.chat, page.key) {
            let opened = data.facts.get("room").is_some_and(Value::is_object);
            if opened { chat.controls(&mut data.facts, &self.settings); }
            if opened {
                if call.is_none() { self.add_exchanges(&mut data.facts); }
                if window_write { data.facts.insert("window".into(), Value::Bool(true)); }
                if !self.settings.write_routes.contains("/api/owner/react") { data.facts.remove("reacts"); }
            }
        } else if window_write && page.key == "on-you" {
            data.facts.insert("answers".into(), serde_json::json!(["verdict", "window"]));
            data.facts.insert("window".into(), Value::Bool(true));
        } else if page.key == "on-you" && device.is_some() && self.settings.write_routes.contains(crate::decisions::PANE_CHOOSE) {
            data.facts.insert("chooses".into(), Value::Bool(true));
        }
        // After every way above, a read-only one too: the read of a lane names every other one, also where nothing was said yet.
        if call.is_some() { window::call_page(&mut data.facts); }
        if is_json && signed_in && page.key == "chat" { self.count_presence(&mut data.facts); }
        lap("hiding");
        let status = if data.facts.contains_key("status") { data.facts.remove("status") } else { None };
        let status = status.and_then(|s| s.as_u64()).map_or(200, |s| s as u16);

        if is_json {
            let body = if gen > 0 {
                if let Some((_, bytes)) = self.cache.get_json(page.key, read_only, gen) {
                    bytes
                } else {
                    let encoded = render_json_envelope(page, &data);
                    self.cache
                        .put_json(page.key, read_only, gen, 200, encoded.clone());
                    encoded
                }
            } else {
                render_json_envelope(page, &data)
            };
            let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
            self.metrics
                .note_page_wall(page.key, spent_ms, Some(0.0), gauge, cold_fill);
            self.metrics
                .note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
            fleetd_infra::dutyio::book(&format!("console:json:{}", page.key), None, cpu_mark);
            return Dispatch::Response(HttpResponse {
                status,
                content_type: "application/json; charset=utf-8".into(),
                body,
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        }

        let cross_nav = matches!(
            request.header("sec-fetch-site"),
            Some("cross-site" | "same-site")
        );
        let query_adv = target.query.get("advanced").and_then(Value::as_str);
        let cookie_adv = if cross_nav {
            String::new()
        } else {
            cookie_value(request.header("cookie"), "advanced")
        };
        let mut extra_headers = String::new();
        if let Some(cookie) = renewal {
            extra_headers.push_str(&format!(
                "Set-Cookie: {}\r\n",
                cookie_for_listener(&cookie, listener)
            ));
        }
        let effective_adv = if !cross_nav && matches!(query_adv, Some("0" | "1")) {
            let val = query_adv.unwrap_or("0");
            let adv = cookie_for_listener(
                &format!("advanced={val}; Path=/; SameSite=Strict; HttpOnly"),
                listener,
            );
            extra_headers.push_str(&format!("Set-Cookie: {adv}\r\n"));
            val == "1"
        } else if cookie_adv == "1" || cookie_adv == "0" {
            cookie_adv == "1"
        } else {
            self.settings.user_mode == "engineer"
        };

        let token = if (owner_ok || window_write)
            && !self.settings.write_routes.is_empty()
        {
            Some(self.write_token.as_str())
        } else {
            None
        };
        let chat_page = page.key == "chat" && self.chat.is_some();
        let on_you_page = page.key == "on-you" && self.decisions.is_some();
        let has_route = |rs: &[&str]| !read_only && token.is_some() && rs.iter().any(|r| self.settings.write_routes.contains(*r));
        let (can_act, can_exp, can_mod) = (has_route(ACTUATOR_ROUTES), has_route(EXPERT_ROUTES), has_route(MODEL_ROUTES));
        let page_write = match page.key { "actuators" => can_act, "experts" => can_exp, "models" => can_mod, _ => !read_only };
        let door = match listener {
            // These two hold their own forms, so "the door" is this console itself; a console set to read only has none.
            ListenerKind::Loopback if owner_ok && matches!(page.key, "settings" | "seats" | "guards") =>
                (self.authority.signs_in_owner() && !self.settings.write_routes.is_empty()).then(|| device::CONTROLS.to_owned()),
            ListenerKind::Loopback if owner_ok => self.authority.door_url().filter(|_| !self.settings.write_routes.is_empty()),
            // Every page that draws a press of device::control_post, or the way to one, is named here.
            ListenerKind::Tailnet | ListenerKind::TailnetTls
                if owner_ok && matches!(page.key, "home" | "work" | "settings" | "guards" | "seats" | "team" | "quota" | "roster" | "capacity")
                && self.default_inline_policy() => Some(device::CONTROLS.to_owned()),
            _ => None,
        };
        if page.key == "work" && signed_in && door.is_none() {
            let why = if owner_ok { self.no_door(listener) } else { "Open Work on a device where you are signed in.".to_owned() };
            data.facts.insert("no_door".into(), Value::from(why));
        }
        if matches!(page.key, "sessions" | "projects") && owner_ok && listener != ListenerKind::Loopback && door.is_none() {
            let why = if self.settings.write_routes.is_empty() { self.no_door(ListenerKind::Loopback) } else { "The presses of this page are on the hub.".to_owned() };
            data.facts.insert("no_door".into(), Value::from(why));
        }
        let tray = (page.key == "sessions").then(|| crate::pages_tail::tray_cut(&target.query, self.settings.tray_max));
        let query = tray.as_ref().unwrap_or(&target.query);
        let mut main = if chat_page {
            let mut facts = data.facts.clone();
            if !read_only && call.is_none() && !facts.get("room").is_some_and(Value::is_object) {
                if let Some(chat) = &self.chat { chat.controls(&mut facts, &self.settings); }
            }
            if signed_in && call.is_none() { self.add_agents(&mut facts); self.add_doing(&mut facts); }
            self.count_presence(&mut facts);
            Some(crate::chat::draw(&Value::Object(facts)))
        } else if on_you_page {
            Some(crate::decisions::draw_on_you_with(&data, &self.settings, &target.query))
        } else if page.key == "health" {
            Some(crate::health_page::draw(&data, &target.query))
        } else if page.key == crate::activity_page::PAGE.key {
            Some(crate::activity_page::draw(&data, page.path, &target.query))
        } else if page.key == "seats" {
            let can_dm = !read_only && self.settings.write_routes.contains("/api/owner/dm");
            let press = owner_ok && !read_only && token.is_some() && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
            let zone = crate::render::display_zone(&self.settings);
            let missing = if owner_ok { self.missing_buttons(listener, door.is_some()) } else { None };
            // One agent's page reads his private lane with it, only for him. The Team tab reads what he last asked of each agent,
            // and the lane as Chat draws it of the one he writes to (`to`).
            let wrote = std::cell::OnceCell::new();
            let lane = |seat: &str| self.chat.as_deref().map_or_else(|| serde_json::json!({"why": "The chat page is not mounted here."}), |chat| {
                let last = Map::from_iter([("last".to_owned(), Value::from("5"))]);
                let word = |k: &str| target.query.get(k).and_then(Value::as_str).unwrap_or_default();
                if word("tab") != "team" || !word("seat").is_empty() { return chat.read(&fleetd_chat::store::dm_room(seat), &last, &self.settings).1["room"].take(); }
                let mut order = chat.order_to(seat, wrote.get_or_init(|| {
                    let wrote = chat.wrote_last(&self.store.agents().unwrap_or_default());
                    let answers = self.store.answers(&wrote, self.settings.chat_quiet_days);
                    (wrote, answers)
                }), &self.settings);
                if word("to") == seat { order["talk"] = chat.talk(seat, self.store.lane_said(seat), &last, &self.settings).into(); }
                order
            });
            // An agent the list left without words (its state did not read) still has them read for its own page.
            let mut own = None;
            if let Some(seat) = target.query.get("seat").and_then(Value::as_str).filter(|_| signed_in) {
                let mut one = data.clone();
                self.store.enrich_said(&mut one, Some(seat.trim()), false);
                own = Some(one);
            }
            // Signed out nothing is read: a reason can tell of an account.
            let places = if signed_in { self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", gauge)).map(|board| crate::live::free_places(&board)) } else { Ok(Map::new()) };
            let reads = crate::pages_people_trace::SeatsReads { places: &places, tasks: &|| crate::home_work::task_rows(self.tasks.as_ref()), open_rows: &|| self.tasks.as_ref().map(|f| f()), lane: &lane, starting: &|seat| self.decisions.as_ref().is_some_and(|d| d.starting(seat)),
                chart: &|project| self.waited_chart(project, data.facts.get("records"), self.settings.effective_ttl_s("seats", gauge)), owner: self.decisions.as_ref().map_or("", |d| d.owner_name()), ask_label: self.settings.owner_ask_label.trim(),
                waits: &|| self.decisions.as_ref().ok_or_else(String::new)?.waiting_titles(&self.settings).map(|all| all.into_iter().map(|(_, title, seat)| (title, seat)).collect()),
                global: Some(&self.store.global_dir()) };
            let can_picture = can_dm && self.settings.write_routes.contains(CHAT_IMAGE_PATH);
            let hand = crate::look_seats::Hand { door: door.as_deref(), can_dm, can_picture, signed_in, missing: missing.as_deref(), press };
            Some(crate::pages_people_trace::draw_seats_page(own.as_ref().unwrap_or(&data), hand, &target.query, &zone, &reads))
        } else if page.key == "signing" {
            let hold_s = self.settings.signing_seats_ttl_s + self.settings.effective_ttl_s(page.key, gauge);
            Some(crate::pages_tail::draw_signing_page(&data, &target.query, &crate::render::display_zone(&self.settings), true, hold_s))
        } else if page.key == crate::due_truth::PAGE.key {
            Some(crate::due_truth::draw(&data))
        } else if page.key == "home" {
            // The tab of all tiles names no agent's words, so it reads none.
            let going = if signed_in && crate::home_work::shows_now(&target.query) { self.going() } else { Vec::new() };
            Some(crate::home_work::draw_home(&data, door.as_deref(), &target.query, &self.settings, signed_in.then_some(&going)))
        } else if page.key == "nodes" {
            let node_press = owner_ok && listener == ListenerKind::Loopback && token.is_some();
            Some(crate::nodes_page::draw(&data, &self.settings, &target.query, node_press, signed_in))
        } else if page.key == "map" {
            Some(crate::map_page::draw(&data, &target.query))
        } else if page.key == "rainbow-compact" {
            Some(crate::rainbow_compact::draw(&data, &self.settings))
        } else if page.key == "climbs" {
            Some(crate::climbs_page::draw(&data, signed_in))
        } else if matches!(page.key, "guards" | "choices") {
            let press = owner_ok && !read_only && token.is_some() && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
            Some(if page.key == "guards" { crate::guards_page::draw(&data, press) } else {
                crate::choices_page::draw(&data, press, target.query.get("project").and_then(Value::as_str).unwrap_or_default(), &crate::render::display_zone(&self.settings))
            })
        } else if page.key == "sessions" {
            Some(crate::pages_tail::draw_sessions_page(&data, door.as_deref(), query))
        } else {
            crate::pages_b1::draw(page, &data, &target.query, page_write, door.as_deref())
                .or_else(|| crate::render::draw_view(page.key, &data, door.as_deref(), &target.query, &self.settings.work_default))
        };
        if let Some(body) = &mut main {
            // Inside the sheet, under the sections; the board's chart stays the first thing on its page.
            // On You says it on each card.
            if let Some(line) = crate::signed::line(&data).filter(|_| !on_you_page) {
                let sheet = body.find("<section class=\"sheet\"").and_then(|at| body[at..].find('>').map(|end| at + end + 1));
                body.insert_str(if page.key == crate::activity_page::PAGE.key { body.len() } else { sheet.unwrap_or(0) }, line);
            }
            let may = !read_only && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
            // What he searched for or opened comes first, so there the table stays away.
            let looks = ["q", "setting"].iter().any(|k| target.query.get(*k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty()));
            if page.key == "settings" && owner_ok && !looks && target.query.get("product").and_then(Value::as_str) != Some("fab") {
                if let Some(hub) = &self.push {
                    body.push_str(&hub.notice_table());
                }
            }
            // Beside an open setting's form, what its history offers to put back: read at the press, for him alone.
            if let (true, Some(asked), Some(at)) = (page.key == "settings" && owner_ok && door.is_some(), target.query.get("setting").and_then(Value::as_str), body.find(crate::pages_tail::SET_ROW)) {
                let ledger = self.store.global_path("settings-changes.jsonl");
                // Asked of the product the press writes through.
                let end = self.decisions.as_ref().and_then(|d| crate::owner_writes::settings_product(d).ok()).and_then(|p| p.lookup(asked, None)).and_then(|(_, source)| crate::pages_tail::end_of(&source));
                body.insert_str(at + crate::pages_tail::SET_ROW.len(), &crate::pages_tail::earlier_values(&data, asked, &ledger, self.decisions.as_ref().map_or("", |d| d.owner_name()), &crate::render::display_zone(&self.settings), end));
            }
            if let (true, Some(at), Some(d)) = (page.key == "capacity" && owner_ok && may, body.find(crate::capacity_page::POOLS), self.decisions.as_ref()) {
                body.insert_str(at, &crate::spend::draw(d, &data, &crate::render::display_zone(&self.settings)));
            }
            // The form this address asks for, before the rest of its page.
            if owner_ok && may && !(page.key == "projects" && crate::pages_ops_supply::no_project(&data, &target.query).is_some()) {
                let read = |path: &str, param: &str| self.authority.device_read(path, param);
                if let Some(panel) = crate::owner_forms::panel(page.key, query, device.is_none(), &read) {
                    let sheet = body.find("<section class=\"sheet\"").and_then(|at| body[at..].find('>').map(|end| at + end + 1));
                    body.insert_str(sheet.unwrap_or(0), &panel);
                }
            }
            if owner_ok && matches!(page.key, "home" | "on-you") {
                let door = self.authority.door_url().filter(|_| device.is_none());
                let away = self.decisions.as_ref().map(|d| d.read_posture()["away"]["state"].as_str().unwrap_or("unknown").to_owned());
                // On You opens with what waits for him; who he is signed in as stands under it, beside the way out.
                let at = if on_you_page { body.len() } else { 0 };
                body.insert_str(at, &signed_in_line(device.map(|d| d.name.as_str()), away.as_deref().filter(|_| may)));
                body.insert_str(at, &unmapped_note(device.map_or(&[], |d| &d.unmapped)));
                body.push_str(&sign_out_line(device.is_some(), door.as_deref()));
            } else if matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
                && read_only
                && !on_hub
                && self.owner_device.is_some()
            {
                let entry = match (device, missing_worker, unidentified) {
                    (Some(_), _, _) => Entry::Device,
                    (None, Some(worker), _) => Entry::Unproven(worker),
                    (None, None, Some(why)) => Entry::Unidentified(why),
                    (None, None, None) => Entry::Viewer,
                };
                let at = if page.key == crate::activity_page::PAGE.key || page.key == "signing" { body.len() } else { 0 };
                body.insert_str(at, &sign_in_card(entry, None));
                body.insert_str(if on_you_page { body.len() } else { at }, &unmapped_note(device.map_or(&[], |d| &d.unmapped)));
            }
        }
        let script = if chat_page { CHAT_SCRIPT.as_str() }
            else if on_you_page && !read_only && token.is_some() { DECIDE_SCRIPT.as_str() }
            else if page.key == "actuators" && can_act { ACTUATORS_SCRIPT.as_str() }
            else if page.key == "experts" && can_exp { EXPERTS_SCRIPT.as_str() }
            else if page.key == "models" && can_mod { MODELS_SCRIPT.as_str() }
            else if page.key == "seats" { if !read_only && token.is_some() { SEATS_SCRIPT.as_str() } else { SHELL_SCRIPT.as_str() } }
            else if page.key == "home" { HOME_SCRIPT.as_str() }
            else if page.key == "nodes" { NODES_SCRIPT.as_str() }
            else { SHELL_SCRIPT.as_str() };
        // Every table sorts and folds the same way; what does it is one file any page with a table asks for.
        let tables = main.as_deref().is_some_and(|m| ["<table", "class=\"agh\""].iter().any(|t| m.contains(t)));
        let opens = if !page.parts.is_empty() || main.as_deref().is_some_and(|m| m.contains(r#"class="ag-list""#)) { PARTS_LOAD } else { "" };
        let script = format!("{script}{opens}{}", if tables { TABLE_LOAD } else { "" });
        let style = match page.key {
            _ if chat_page => CHAT_STYLE.as_str(),
            _ if on_you_page => ON_YOU_STYLE.as_str(),
            "activity" => ACTIVITY_STYLE.as_str(),
            "home" => HOME_STYLE.as_str(),
            "seats" => SEATS_STYLE.as_str(),
            // Climbs draws the Nodes page's tracks.
            "nodes" | "climbs" => NODES_STYLE.as_str(),
            "signing" => SIGNING_STYLE.as_str(),
            "health" => HEALTH_STYLE.as_str(),
            "guards" | "choices" => GUARDS_STYLE.as_str(),
            "capacity" => CAPACITY_STYLE.as_str(),
            "work" => SUPPLY_STYLE.as_str(),
            _ => "",
        };
        let card = target.query.get("card").and_then(Value::as_str).filter(|c| {
            !c.is_empty()
                && c.len() <= 128
                && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        });
        // The rendered write token decides, not the raw one: actuators/experts/models strip it
        // on read-only pages, and a push button whose POST would be refused must not render.
        let rendered_token = if matches!(page.key, "actuators" | "experts" | "models") && !page_write {
            None
        } else {
            token
        };
        let push_key = if device.is_some() && owner_ok && rendered_token.is_some() && self.settings.write_routes.contains(crate::push::PATH) {
            self.push.as_ref().map(|h| h.public_key_b64().to_owned())
        } else {
            None
        };
        // The forms' look goes with a page that holds one, and with his Agents page: a row's buttons make one, and the row comes later.
        let presses = main.as_deref().is_some_and(|m| m.contains(" data-press=\"") || (page.key == "seats" && (rendered_token.is_some() || m.contains(" data-act=\""))));
        let view = [(r#"class="tm""#, &TEAM_STYLE), (r#"class="pane""#, &AGENT_STYLE)].into_iter()
            .find(|(mark, _)| page.key == "seats" && main.as_deref().is_some_and(|m| m.contains(mark))).map_or("", |(_, sheet)| sheet.as_str());
        let style = format!("{style}{view}{}", if presses { PRESS_STYLE.as_str() } else { "" });
        // The theme, chosen by anybody who reads, is kept in the browser for a year.
        let asked = target.query.get("theme").and_then(Value::as_str).filter(|_| !cross_nav).and_then(crate::render::theme_key);
        if let Some(key) = asked {
            let kept = cookie_for_listener(&format!("theme={key}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly"), listener);
            extra_headers.push_str(&format!("Set-Cookie: {kept}\r\n"));
        }
        let theme = asked.or_else(|| crate::render::theme_key(&cookie_value(request.header("cookie"), "theme"))).unwrap_or("");
        // No draw waits for the walk of the rooms: the last count, and a new walk beside.
        let unread = self.chat.as_deref().and_then(|c| c.unread_held(&self.unread_cache));
        self.renew_unread();
        let chat_badge = unread.as_ref().and_then(UnreadSummary::badge);
        let total = unread.as_ref().map(UnreadSummary::total);
        let mentions = unread.as_ref().map_or(0, |u| u.mentions);
        let beacon = (unread.as_ref().map_or(0, |u| u.unread as u64), mentions as u64);
        let badge_pair = chat_badge.as_deref().map(|b| [("chat", b)]);
        let render_opts = RenderOptions {
            write_token: rendered_token,
            advanced: effective_adv, read_only, main: main.as_deref(), style: &style, script: &script,
            reading_only_notice: on_hub && !owner_ok && window.is_none(), beacon,
            push_key: push_key.as_deref(),
            card,
            // The seat activity graph page (always served; not a PAGES row).
            extras: &[&crate::activity_page::PAGE][..],
        };
        let hub_https = self.hub_https_base();
        // An install that set its own list keeps it through an upgrade, and each button the new release adds would be left
        // out in silence. Agents names its own buttons; an empty list is the owner's choice of a console that only reads.
        let routes = &self.settings.write_routes;
        let missing = (owner_ok && page.key != "seats" && !routes.is_empty() && !crate::registry::default_write_routes().is_subset(routes))
            .then(|| format!("Some buttons are missing here: {} Ask an agent to set it back to the default.", self.route_gap()));
        let meta = ShellMeta {
            missing: missing.as_deref(),
            // The direct TCP listener serves HTTP; never infer transport from a Host or forwarding header.
            tailnet_http: listener == ListenerKind::Tailnet,
            hub_https: hub_https.as_deref(),
            https_off: self.https_off(),
            // A draw over the last front's agents is dated as they were read.
            stamp: Some(Stamp::from_page_data(&data, data.facts.get("kept_at").and_then(Value::as_f64).and_then(|at| UtcTimestamp::from_unix_parts(at as i64, 0)).or(read_at), built_at)),
            beacon: total.as_deref(), mentions,
            theme,
            badges: badge_pair.as_ref().map_or(&[], |pair| pair.as_slice()),
            window_ttl: (render_opts.reading_only_notice && self.windows_enabled()).then(|| self.window_ttl()),
            approved_window: window.as_ref().map(|a| (a.device.as_str(), a.until)),
        };
        let mut html = shown(render_html_with_meta(page, &data, &self.settings, render_opts, meta));
        if owner_ok && device.is_some() {
            self.add_call_line(&mut html);
        }
        if signed_in && !gauge && status == 200 { self.count_open(page.key, request); }
        let weight = page_weight(&html);
        self.metrics.record_overweight(page.key, over_budget(&self.settings.budgets, page.key, &weight));
        self.metrics.note_page_wall(page.key, began.elapsed().as_secs_f64() * 1000.0, Some(0.0), gauge, cold_fill);
        self.metrics
            .note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
        fleetd_infra::dutyio::book(&format!("console:draw:{}", page.key), None, cpu_mark);
        Dispatch::Response(HttpResponse {
            status, content_type: "text/html; charset=utf-8".into(),
            body: html.into_bytes(), extra_headers, head_only: request.method == "HEAD",
        })
    }

    /// While a phone call is up: the line at the top of a page of his signed-in device, with what ends the call. With none
    /// up the page gets nothing. console_call.js keeps its time and takes it away when the call is over.
    fn add_call_line(&self, html: &mut String) {
        let (Some(since), Some(main)) = (self.calls.told().up_since, html.find("<main ")) else { return };
        let Some(at) = html[main..].find('>').map(|end| main + end + 1) else { return };
        let ran = window::now().unwrap_or(since).saturating_sub(since);
        html.insert_str(at, &format!(
            "<style>.oncall{{grid-column:1/-1;max-width:none;flex:none;display:flex;justify-content:flex-start;align-items:center;gap:12px;margin:0 0 8px;padding:6px 0;border-bottom:1px solid var(--bad);color:var(--bad);font-weight:700;font-variant-numeric:tabular-nums}}main[data-page=chat]>.oncall{{padding-inline:12px}}.oncall button{{padding:6px 14px;font:inherit;color:var(--bad);background:none;border:1px solid;border-radius:8px}}</style>\
             <p class=\"oncall\" data-since=\"{since}\" data-key=\"{}\">On the line <b>{}:{:02}</b> <button type=\"button\">End call</button></p>\
             <img src=\"data:,\" alt=\"\" hidden onerror=\"import('/console_call.js').then(m=>m.line())\">",
            crate::render::esc(&self.write_token), ran / 60, ran % 60,
        ));
    }

    fn page_opens_path(&self) -> PathBuf { self.store.global_path(".state/console-page-opens.json") }

    /// Count a page a signed-in person opened (crate::page_opens). A count that cannot be kept never fails the page.
    fn count_open(&self, page: &str, request: &HttpRequest) {
        let keep = self.settings.page_opens_days;
        let Some(now) = UtcTimestamp::now().filter(|_| keep > 0 && crate::page_opens::is_open(request)) else { return };
        let phone = request.header("user-agent").is_some_and(|u| u.contains("Mobi"));
        let zone = crate::render::display_zone(&self.settings);
        if let Err(why) = crate::page_opens::note(&self.page_opens_path(), page, phone, now.unix_parts().0, &zone, keep) {
            eprintln!("console: a page open was not counted: {why}");
        }
    }

    fn spawn_background_fill(&self, page: &'static Page, cache_key: String, claim: u64, arg: String, query: Map<String, Value>) {
        let (store, settings) = (self.store.clone(), self.settings.clone());
        let (chat, decisions, front_health) = (self.chat.clone(), self.decisions.clone(), self.front_health.clone());
        // Weak: a fill that held its own pool would drop it, and join its own thread, when the console goes first.
        let (cache, fills_weak, cancel_key) = (Arc::clone(&self.cache), Arc::downgrade(&self.fills), cache_key.clone());
        let (metrics, seat_walk, tasks, due_truth, task_health) = (Arc::clone(&self.metrics), self.seat_walk.clone(), self.tasks.clone(), self.due_truth.clone(), self.task_health.clone());
        let (child_census, roster_sources, live) = (self.child_census.clone(), self.roster_sources.clone(), self.live.clone());
        let submitted = self.fills.submit(Box::new(move || {
            let mut guard = FillClaimGuard { cache: Arc::clone(&cache), key: cache_key.clone(), claim, armed: true };
            let seats_refill = |seats_claim: u64| {
                if let Some(pool) = fills_weak.upgrade() {
                    submit_seats_fill(
                        &pool, store.clone(), seat_walk.clone(), child_census.clone(), roster_sources.clone(),
                        Arc::clone(&cache), Arc::clone(&metrics), seats_claim,
                    );
                } else {
                    cache.cancel_fill("seats", seats_claim);
                }
            };
            let embed_refill = |key: &'static str, claim: u64, seats: Option<Held>| {
                let Some(pool) = fills_weak.upgrade() else { return cache.cancel_fill(key, claim) };
                submit_embed_fill(
                    &pool, key, store.clone(), live.clone(), seat_walk.clone(),
                    Arc::clone(&cache), Arc::clone(&metrics), seats, claim,
                );
            };
            let read_mark = fleetd_infra::proc::thread_read_mark();
            let fresh = fleetd_infra::dutyio::spent(&format!("console:fill:{}", page.key), || read_page_data(
                &store, &settings, chat.as_deref(), decisions.as_deref(),
                front_health.as_deref(), &metrics, seat_walk.as_deref(), tasks.as_ref(), due_truth.as_ref(), task_health.as_ref(),
                child_census.as_deref(), roster_sources.as_deref(), &live,
                &cache, &embed_refill, Some(&seats_refill), None,
                page, &arg, &query,
            ));
            metrics.note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
            let fresh = Held::from(fresh);
            let hidden = cache.has_hidden(&cache_key).then(|| hide_unsigned(&fresh));
            cache.finish_fill_with_hidden(cache_key, claim, fresh, hidden);
            guard.armed = false;
        }));
        if !submitted { self.cache.cancel_fill(&cancel_key, claim); }
    }

    /// A project's places, held as long as the seat read they stand on.
    fn held_chart(&self, project: &str, agents: Option<&Value>, ttl_s: f64) -> Result<Value, String> {
        let key = |project: &str| format!("team:{project}");
        let lead = match self.cache.lookup_cold(&key(project), ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return Ok(Value::Object(held.into_inner().facts)),
            ColdLookup::Stale { data, claim, .. } => {
                if let Some(claim) = claim { self.renew_charts(vec![(project.to_owned(), claim, None)]); }
                return Ok(Value::Object(data.into_inner().facts));
            }
            ColdLookup::Lead(guard) => Some(guard),
            ColdLookup::Miss => None,
        };
        let others: std::collections::BTreeSet<&str> = crate::pages_people_trace::agents_of(agents.filter(|_| lead.is_some()).and_then(Value::as_array).map_or(&[], Vec::as_slice))
            .filter_map(|agent| agent["project"].as_str()).filter(|p| !p.is_empty() && *p != project && self.cache.read_at(&key(p)).is_none()).collect();
        let asked: Vec<&str> = std::iter::once(project).chain(others).collect();
        let mut charts = crate::live::team_charts(self.live.op.as_ref(), &asked)?.into_iter();
        let own = charts.next().unwrap_or_else(|| Err("this server gives no places".to_owned()))?;
        if let Some(guard) = lead {
            guard.commit(pack_chart(own.clone()));
            let mut read = vec![(project, own.clone())];
            for (other, chart) in asked[1..].iter().copied().zip(charts) {
                let Ok(chart) = chart else { continue };
                self.cache.put(key(other), pack_chart(chart.clone()));
                read.push((other, chart));
            }
            self.renew_charts(read.into_iter().filter_map(|(project, chart)| {
                let key = key(project);
                Some((project.to_owned(), self.cache.claim_dated(&key, self.cache.read_at(&key))?, Some(chart)))
            }).collect());
        }
        Ok(own)
    }

    /// [`Self::held_chart`] with who waits on whom, which the first look at a project waits for, up to a second.
    fn waited_chart(&self, project: &str, agents: Option<&Value>, ttl_s: f64) -> Result<Value, String> {
        let (chart, key) = (self.held_chart(project, agents, ttl_s)?, format!("team:{project}"));
        if !chart["waited"].is_null() || self.cache.wait_inflight(&key, Duration::from_secs(1)).is_err() { return Ok(chart); }
        // Of any age, so that no second read is claimed here.
        Ok(match self.cache.lookup_cold(&key, f64::MAX, false, false) { ColdLookup::Fresh(held, _) => Value::Object(held.into_inner().facts), _ => chart })
    }

    /// Each project's places anew under its claim (or as just read) and who waits on whom among them.
    fn renew_charts(&self, asked: Vec<(String, u64, Option<Value>)>) {
        let (cache, op, global) = (Arc::clone(&self.cache), self.live.op.clone(), self.store.global_dir());
        let chat_dir = waits_chat_dir(&global, self.chat.as_deref());
        let claims: Vec<(String, u64)> = asked.iter().map(|(project, claim, _)| (format!("team:{project}"), *claim)).collect();
        let submitted = self.fills.submit(Box::new(move || {
            let mut fills: Vec<_> = asked.into_iter().map(|(project, claim, read)| {
                let key = format!("team:{project}");
                (project, read, claim, FillClaimGuard { cache: Arc::clone(&cache), key: key.clone(), claim, armed: true }, key)
            }).collect();
            for (project, read, claim, guard, key) in &mut fills {
                let chart = || {
                    let mut chart = match read.take() { Some(chart) => chart, None => crate::live::team_charts(op.as_ref(), &[project])?.pop().unwrap_or_else(|| Err(String::new()))? };
                    crate::pages_people_trace::read_waits(&mut chart, &global, &chat_dir);
                    Ok::<_, String>(chart)
                };
                match fleetd_infra::dutyio::spent("console:fill:team", chart) {
                    Ok(chart) => { cache.finish_fill(key.clone(), *claim, pack_chart(chart)); }
                    // The next draw reads it itself and says why it did not read.
                    Err(_) => cache.forget(&[key]),
                }
                guard.armed = false;
            }
        }));
        if !submitted { for (key, claim) in claims { self.cache.cancel_fill(&key, claim); } }
    }

    /// Count the unread rooms anew beside whoever asked, one walk at a time.
    fn renew_unread(&self) {
        let Some(chat) = self.chat.clone() else { return };
        {
            let mut st = self.unread_cache.lock().unwrap_or_else(|p| p.into_inner());
            if st.filling { return; }
            st.filling = true;
        }
        let (cap, walk) = (self.settings.chat_unread_cap, Walking(Arc::clone(&self.unread_cache)));
        let _ = self.fills.submit(Box::new(move || {
            fleetd_infra::dutyio::spent("console:fill:unread", || {
                chat.unread_summary(cap, &walk.0);
            });
        }));
    }

    /// Returns once no walk of the unread rooms is on its way, so that the next draw carries what it counted.
    #[cfg(debug_assertions)]
    pub fn unread_settled(&self) {
        let st = self.unread_cache.lock().unwrap_or_else(|p| p.into_inner());
        let walked = Arc::clone(&st.walked);
        drop(walked.wait_timeout_while(st, std::time::Duration::from_secs(60), |st| st.filling));
    }

    fn read_part(&self, page: &Page, part: &str) -> PageData {
        if page.key == "signing" && part == "receipts" {
            return self.store.read_signing_receipts();
        }
        self.store.read_page(page, &Map::new())
    }

    fn serve_sse<S: Read + Write>(
        &self,
        stream: &mut S,
        (room, said): (&str, Option<u64>),
        head_only: bool,
        max_events: Option<usize>,
        closing: &AtomicBool,
        call: Option<&PostGate>,
    ) -> io::Result<()> {
        let Some(_stream_guard) = self.limiter.try_admit_stream(self.settings.max_streams()) else {
            let msg = format!(
                "too many open streams: console.max_connections less {} kept for pages",
                self.settings.stream_page_slots
            );
            return write_http_response(stream, HttpResponse::plain(503, &msg), false);
        };
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
        )?;
        stream.flush()?;
        if head_only {
            return Ok(());
        }
        let generation = || self.chat.as_ref()?.generation(room);
        let gone = b"event: gone\ndata: no such room\n\n";
        let Some(mut gen) = generation() else {
            stream.write_all(gone)?;
            return stream.flush();
        };
        write!(
            stream,
            "retry: {}\nevent: hello\ndata: {gen}\n\n",
            self.settings.stream_retry_ms
        )?;
        stream.flush()?;
        let mut emitted = 1usize;
        if max_events.is_some_and(|m| emitted >= m) {
            return Ok(());
        }
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(self.settings.stream_hold_s.max(1) as f64);
        let poll = Duration::from_millis(self.settings.stream_poll_ms.max(10));
        let mut beat = Instant::now();
        let mut follow = said.and_then(|at| self.store.follow(room, at));
        let mut looked: Option<Instant> = None;
        let mut asked = Instant::now();
        while Instant::now() < deadline && !closing.load(Ordering::SeqCst) {
            thread::sleep(poll);
            if let Some(call) = call.filter(|_| asked.elapsed() >= CALL_ASKED_EVERY) {
                asked = Instant::now();
                if !call.open() { break; }
            }
            // A reader who left is only noticed by a write, so a quiet stream says nothing now and then instead of
            // holding its place until the deadline.
            if beat.elapsed() >= STREAM_BEAT {
                beat = Instant::now();
                if stream.write_all(b":\n\n").and_then(|()| stream.flush()).is_err() { break; }
            }
            let spoke = follow.as_mut().filter(|_| looked.is_none_or(|at| at.elapsed() >= FOLLOW_EVERY)).is_some_and(|f| { looked = Some(Instant::now()); f.spoke() });
            match generation() {
                None => {
                    let _ = stream.write_all(gone);
                    let _ = stream.flush();
                    break;
                }
                Some(next_gen) if next_gen != gen || spoke => {
                    gen = next_gen;
                    if write!(stream, "event: change\ndata: {gen}\n\n").is_err()
                        || stream.flush().is_err()
                    {
                        break;
                    }
                    emitted += 1;
                    if max_events.is_some_and(|m| emitted >= m) {
                        break;
                    }
                }
                Some(_) => {}
            }
        }
        // Ended by its hold alone: the page asks again at once, not after the wait it keeps for a server that is gone.
        if Instant::now() >= deadline {
            let _ = stream.write_all(b"retry: 100\n\n");
        }
        Ok(())
    }

    /// The last exchanges of the agent whose private lane is open, from its own transcript (crate::sensors::lane_said),
    /// with the sealing `sensors::Scope` gives it. Only for a reader who may write to that
    /// agent. Its words are the agent's own session, so the caller reaches this only on a draw that passed the gate.
    fn add_exchanges(&self, facts: &mut Map<String, Value>) {
        let Some(room) = facts.get_mut("room").and_then(Value::as_object_mut) else { return };
        let Some(seat) = room.get("seat").and_then(Value::as_str).map(str::to_owned) else { return };
        room.insert("said".into(), self.store.lane_said(&seat));
    }

    /// The agents in Chat's list as he looks for them, each with its newest answer. Only on a draw for a reader who is
    /// signed in: the answers are the agents' own sessions, so they go on this draw and never into the held page.
    fn add_agents(&self, facts: &mut Map<String, Value>) {
        if facts.get("dms") != Some(&Value::Bool(true)) { return; }
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(self.held_seats().as_ref())) else { return };
        chat.his_agents(facts, &agents, &self.store.global_dir(), self.settings.chat_rooms_shown);
        let Some(rooms) = facts.get_mut("rooms").and_then(Value::as_array_mut) else { return };
        let ask = rooms.iter().filter(|r| r["seat"].is_string()).map(|r| serde_json::json!({"seat": r["seat"], "state": "listed"})).collect();
        let mut read = PageData::ready(Vec::new(), Map::from_iter([("records".to_owned(), Value::Array(ask))]));
        self.store.enrich_said(&mut read, None, true);
        let said = read.facts.get("records").and_then(Value::as_array).into_iter().flatten();
        for (room, one) in rooms.iter_mut().filter(|r| r["seat"].is_string()).zip(said) { room["said"] = one["said"].clone(); }
    }

    /// Every agent that has a record here and has not left; None when there is none.
    fn agents_here(&self, held: Option<&Held>) -> Option<Vec<crate::sensors::Agent>> {
        let mut agents = self.store.agents()?;
        let records = held.and_then(|h| h.facts.get("records")).and_then(Value::as_array);
        let gone: std::collections::BTreeSet<&str> = records.into_iter().flatten()
            .filter(|r| matches!(r["state"].as_str(), Some("Archived" | "Gone" | "Retired" | fleetd_seats::state::NOT_STARTED))).filter_map(|r| r["seat"].as_str()).collect();
        agents.retain(|a| !gone.contains(a.seat.as_str()));
        (!agents.is_empty()).then_some(agents)
    }

    /// Home's agents, in the order Chat lists them, each with what it last said has changed. Only on a draw for a reader who
    /// is signed in, and never in the held page: the words are the agents' own sessions.
    fn going(&self) -> Vec<crate::look_home::Going> {
        // Home's own read keeps the Agents page's fresh; a draw asks for no other.
        let held = self.cache.get("seats", f64::MAX).map(|(held, _)| held);
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(held.as_ref())) else { return Vec::new() };
        let global = self.store.global_dir();
        let first = chat.first_agents(&agents, &global, crate::home_work::AGENTS_SHOWN);
        let nothing = PageData::ready(Vec::new(), Map::new());
        crate::pages_people_trace::going_of(held.as_deref().unwrap_or(&nothing), &first, &self.board_cache.held().map(|board| crate::live::free_places(&board)).unwrap_or_default(), |seats| self.store.statuses(seats), &crate::render::display_zone(&self.settings), &global)
    }

    /// The read the Agents page holds. One past its time is used, and refilled behind the draw.
    fn held_seats(&self) -> Option<Held> {
        match self.cache.lookup("seats", self.settings.seats_ttl_s) {
            crate::cache::CacheLookup::Fresh(held, _) => Some(held),
            crate::cache::CacheLookup::Stale { data, claim, .. } => {
                if let (Some(claim), Some(page)) = (claim, page_by_key("seats")) {
                    self.spawn_background_fill(page, "seats".to_owned(), claim, String::new(), Map::new());
                }
                Some(data)
            }
            crate::cache::CacheLookup::Miss => None,
        }
    }

    /// Who is up, of every agent (pages_people_trace::agents_of), by Home's own rule (home_work::is_up), from the read the
    /// Agents page holds: with none held the room says nothing of it.
    fn count_presence(&self, facts: &mut Map<String, Value>) {
        let Some(presence) = facts.get_mut("room").and_then(|r| r.get_mut("presence")).filter(|p| p.is_object()) else { return };
        let Some(held) = self.held_seats() else { return };
        let Some(records) = held.facts.get("records").and_then(Value::as_array) else { return };
        let (global, now) = (self.store.global_dir(), crate::home_work::now_s() as f64);
        let here: Vec<&Value> = crate::pages_people_trace::agents_of(records).collect();
        let up: Vec<&str> = here.iter().filter(|r| crate::home_work::is_up(&global, r, now)).filter_map(|r| r["seat"].as_str()).collect();
        *presence = serde_json::json!({"up": up, "of": here.len()});
    }

    /// What the room's speakers do now, from the read the Agents page holds: never a read of its own, so a room is drawn as
    /// fast with it. One past its time is used and refilled behind the draw, as every held page is.
    fn add_doing(&self, facts: &mut Map<String, Value>) {
        let Some(room) = facts.get_mut("room").filter(|r| r.is_object()) else { return };
        let speakers = crate::chat::speakers(room);
        if speakers.is_empty() { return; }
        let Some(held) = self.held_seats() else {
            room["doing_note"] = Value::from("not read yet; the Agents page has it");
            return;
        };
        let tasks = crate::home_work::task_rows(self.tasks.as_ref());
        room["doing"] = crate::pages_people_trace::doing_of(&held, &speakers, &tasks, &crate::render::display_zone(&self.settings));
    }

    fn write_payload<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> Result<Value, HttpResponse> {
        let too_large = || HttpResponse::plain(413, "the body is required, and at most console.max_request_bytes");
        let size = request.header("content-length").and_then(|x| x.parse::<usize>().ok())
            .filter(|size| *size <= self.settings.max_request_bytes).ok_or_else(too_large)?;
        if size == 0 { return Ok(Value::Object(Map::new())); }
        let mut body = vec![0u8; size];
        stream.read_exact(&mut body).map_err(|_| too_large())?;
        serde_json::from_slice(&body).map_err(|_| HttpResponse::json(400, serde_json::json!({"error":"the body is JSON"})))
    }

    /// The audio body for [`VOICE_STT_PATH`]: Content-Length bytes up to the effective cap (4 MiB),
    /// enforced on the declared length before a byte is buffered, so an oversize segment is
    /// refused (413) without the front holding it, the same refusal `voice_stt` would answer
    /// after the read. A partial segment is never forwarded upstream ([`voice_body`]).
    fn answer_voice_stt<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let cap = self
            .chat
            .as_ref()
            .map(|chat| chat.voice_stt_max_audio_bytes())
            .unwrap_or(VOICE_STT_MAX_BODY_BYTES)
            .min(VOICE_STT_MAX_BODY_BYTES);
        let started = Instant::now();
        let audio = match voice_body(request, stream, cap, "4194304 bytes (4 MiB)") {
            Ok(audio) => audio,
            Err(refused) => return refused,
        };
        let content_type = request.header("content-type").unwrap_or("").to_owned();
        let turn = VoiceTurnMeta { body_ms: started.elapsed().as_millis() as u64, ..voice_turn_meta(request) };
        match self.chat.as_ref().map(|chat| chat.voice_stt(&audio, &content_type, Some(&turn))) {
            Some((status, body)) => HttpResponse::json(status, body),
            None => HttpResponse::json(
                503,
                serde_json::json!({"error": "the chat page is not mounted; voice/stt has no upstream"}),
            ),
        }
    }

    /// The picture for [`CHAT_IMAGE_PATH`], refused by its declared size before a byte of it is read.
    fn answer_chat_image<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let Some(chat) = self.chat.as_ref() else {
            return HttpResponse::json(503, serde_json::json!({"error": "the chat page is not mounted"}));
        };
        let cap = chat.image_max_bytes();
        let size = request.header("content-length").and_then(|x| x.parse::<usize>().ok()).filter(|size| (1..=cap).contains(size));
        let mut bytes = vec![0u8; size.unwrap_or(0)];
        if size.is_none() || stream.read_exact(&mut bytes).is_err() {
            // A count of bytes reads as nothing to a person on a phone, so the limit goes in the words he uses for size.
            let most = if cap >= 1 << 20 {
                let mb = cap as f64 / (1u64 << 20) as f64;
                if mb.fract() == 0.0 { format!("{mb:.0} MB") } else { format!("{mb:.1} MB") }
            } else {
                let kb = cap as f64 / 1024.0;
                if kb.fract() == 0.0 { format!("{kb:.0} KB") } else { format!("{kb:.1} KB") }
            };
            return HttpResponse::json(413, serde_json::json!({"error": format!("a picture is at most {most}. Send a smaller one, or a screenshot of it.")}));
        }
        let (status, body) = chat.image(&bytes, self.settings.chat_images_max_total_bytes);
        HttpResponse::json(status, body)
    }

    fn answer_voice_eot<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let audio = match voice_body(request, stream, crate::chat::VOICE_EOT_MAX_BODY_BYTES, "524288 bytes (512 KiB)") {
            Ok(audio) => audio,
            Err(refused) => return refused,
        };
        let content_type = request.header("content-type").unwrap_or("").to_owned();
        match self.chat.as_ref().map(|chat| chat.voice_eot(&audio, &content_type)) {
            Some((status, body)) => HttpResponse::json(status, body),
            None => HttpResponse::json(200, serde_json::json!({"complete": false, "fallback": true})),
        }
    }

    fn answer_write<S: Read>(
        &self,
        path: &str,
        request: &HttpRequest,
        body_stream: &mut S,
        addr: SocketAddr,
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
    ) -> HttpResponse {
        let from = device.map_or(SentFrom::Hub.into(), |d| Sender { from: SentFrom::Device, name: Some(d.name.clone()) });
        // Every voice request first holds the kept recordings to the setting, voice on or off.
        if path.starts_with("/api/owner/voice/") {
            self.sweep_voice_recordings();
        }
        let response = if path == VOICE_STT_PATH {
            self.answer_voice_stt(request, body_stream)
        } else if path == VOICE_EOT_PATH {
            self.answer_voice_eot(request, body_stream)
        } else if path == CHAT_IMAGE_PATH {
            self.answer_chat_image(request, body_stream)
        } else {
        let payload = match self.write_payload(request, body_stream) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let Some(fields) = payload.as_object() else {
            return HttpResponse::json(
                400,
                serde_json::json!({"error": "the body is a JSON object"}),
            );
        };
        if let Some(d) = device.filter(|_| path == device::SIGN_OUT) {
            let Ok(_serial) = self.window_changes.lock() else { return HttpResponse::plain(503, "Cannot confirm sign-out.") };
            if window::now().and_then(|now| self.windows.sign_out(&d.binding, now).ok()).is_none() {
                return HttpResponse::plain(503, "Unable to revoke windows. Sign out again.");
            }
            let token = cookie_value(request.header("cookie"), "fleet_owner");
            let Some(clear) = self.authority.sign_out_device(&token) else {
                return HttpResponse::plain(503, "Sign out could not be confirmed.");
            };
            let mut response = HttpResponse::json(200, serde_json::json!({"ok":true}));
            response.extra_headers = format!("Set-Cookie: {}\r\n", cookie_for_listener(&clear, listener));
            response
        } else if device::control_post(path) || device::hub_post(path) {
            match crate::door::validate_post_shape(path, fields) {
                Err(why) => HttpResponse::json(400, serde_json::json!({"error":why,"code":"invalid_shape"})),
                Ok(()) => self.dispatch_write(path, payload, from),
            }
        } else if path == crate::push::PATH {
            match device {
                // A worker's "shown" is a machine's receipt: nothing goes into the record of the owner's writes
                // and it never extends the device's session.
                Some(d) if matches!(fields.get("action").and_then(Value::as_str), Some(crate::push::SHOWN | crate::push::OPENED)) => return self.answer_push(&d.binding, self.is_phone(addr, d), fields),
                Some(d) => {
                    let mut response = self.answer_push(&d.binding, false, fields);
                    if let Some(cookie) = self.device_cookie(request, d) {
                        response.extra_headers.push_str(&format!(
                            "Set-Cookie: {}\r\n",
                            cookie_for_listener(&cookie, listener)
                        ));
                    }
                    response
                }
                None => HttpResponse::json(403, serde_json::json!({"error":"Push subscriptions belong to a signed-in owner device."})),
            }
        } else if path == crate::decisions::PANE_CHOOSE {
            let (Some(d), Some(store)) = (device, &self.decisions) else {
                return HttpResponse::json(403, serde_json::json!({"error":"Answer this on a device where you are signed in. Nothing was chosen."}));
            };
            let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
            let (status, body) = store.choose_in_pane(fields);
            // The history says who chose what, and for whom.
            let of = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or("").chars().take(200).collect::<String>();
            return self.with_write_receipt(path, HttpResponse::json(status, body), &format!("{} \u{b7} {} \u{b7} {}", d.binding, of("seat"), of("choice")));
        } else if matches!(path, VOICE_WARM_PATH | VOICE_CALL_PATH | VOICE_TTS_PATH) {
            self.answer_voice(path, fields, None)
        } else {
            self.dispatch_write(path, payload, from)
        }
        };
        let label = device.map_or("hub:loopback", |d| d.binding.as_str());
        self.with_write_receipt(path, response, label)
    }

    /// The voice addresses that take JSON.
    fn answer_voice(&self, path: &str, fields: &Map<String, Value>, window: Option<&str>) -> HttpResponse {
        if path == VOICE_WARM_PATH {
            if let Some(chat) = &self.chat {
                chat.voice_warm();
            }
            HttpResponse { status: 204, content_type: "text/plain; charset=utf-8".into(), body: Vec::new(), extra_headers: String::new(), head_only: false }
        } else if path == VOICE_CALL_PATH {
            match self.chat.as_ref().map(|chat| chat.voice_call(fields, window)) {
                Some((status, body)) => HttpResponse::json(status, body),
                None => HttpResponse::json(503, serde_json::json!({"error": "the chat page is not mounted"})),
            }
        } else {
            match self.chat.as_ref().map(|chat| chat.voice_tts(fields)) {
                Some(crate::chat::VoiceTts::Audio { status, content_type, body }) => HttpResponse {
                    status,
                    content_type,
                    body,
                    extra_headers: String::new(),
                    head_only: false,
                },
                Some(crate::chat::VoiceTts::Json(status, body)) => HttpResponse::json(status, body),
                None => HttpResponse::json(503, serde_json::json!({"error": "the chat page is not mounted; voice/tts has no upstream"})),
            }
        }
    }

    fn answer_push(&self, device: &str, phone: bool, fields: &Map<String, Value>) -> HttpResponse {
        let Some(hub) = &self.push else {
            return HttpResponse::json(503, serde_json::json!({"error":"Push is not configured on this console."}));
        };
        let (status, body) = hub.handle_post(device, phone, fields);
        HttpResponse::json(status, body)
    }

    fn with_write_receipt(&self, path: &str, response: HttpResponse, label: &str) -> HttpResponse {
        if self.authority.signs_in_owner() && self.authority.record_console_write(path, response.status, label).is_err() {
            return HttpResponse::json(503, serde_json::json!({"code":"unknown", "error":"Outcome UNKNOWN: receipt unavailable. Check the result before retrying."}));
        }
        response
    }

    fn dispatch_write(&self, path: &str, payload: Value, from: Sender) -> HttpResponse {
        // RAII Drop guard guarantees cache invalidation even if writer errors or panics.
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
        let pressed_on = from.clone();
        if let (Some(chat), Some(fields)) = (&self.chat, payload.as_object()) {
            let answered = match path {
                "/api/owner/chat" => Some(chat.post(fields, from)),
                "/api/owner/chat/open" => Some(chat.open(fields, from)),
                "/api/owner/chat/read" => Some(chat.mark_read(fields)),
                "/api/owner/chat/signs" => Some(chat.note_signs(fields)),
                "/api/owner/meld/open" => Some(chat.open_meld(fields)),
                "/api/owner/reply" => Some(chat.reply(fields, from)),
                "/api/owner/react" => Some(chat.react(fields)),
                "/api/owner/dm" => Some(chat.dm(fields, from)),
                _ => None,
            };
            if let Some((status, body)) = answered {
                return HttpResponse::json(status, body);
            }
        }
        if let (Some(decisions), Some(fields)) = (&self.decisions, payload.as_object()) {
            if let Some((status, body)) = decisions.handle_post_from(path, fields, Some(&pressed_on)) {
                return HttpResponse::json(status, body);
            }
        }
        match self.writer.write(path, payload) {
            Ok(outcome) => HttpResponse::json(outcome.status, outcome.body),
            Err(err) => {
                let mut value = Map::new();
                value.insert("error".into(), Value::String(err.error));
                if let Some(code) = err.code {
                    value.insert("code".into(), Value::String(code));
                }
                HttpResponse::json(err.status, Value::Object(value))
            }
        }
    }

    fn check_loopback_page(&self, request: &HttpRequest, peer: IpAddr) -> Result<(), &'static str> {
        if !is_loopback_peer(peer) {
            return Err(
                "a write is made from a loopback socket on your laptop; non-loopback peers may not write",
            );
        }
        let Some(host) = request.header("host") else {
            return Err(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        };
        let Some((name, Some(port))) = split_host(host) else {
            return Err(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        };
        if port != self.settings.port || !is_local_name(&name, &self.settings.host_name) {
            return Err(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        }
        let expected_origin = format!("http://{}:{}", host_printable(&name), self.settings.port);
        if request.header("origin").map(str::to_ascii_lowercase) != Some(expected_origin) {
            return Err("a write comes from this console's own page (its Origin)");
        }
        if request.header("sec-fetch-site") != Some("same-origin") {
            return Err("a write comes from this console's own page (Sec-Fetch-Site)");
        }
        if request.header("content-type").and_then(|v| v.split(';').next()).map(str::trim).map(|v| v.eq_ignore_ascii_case("application/json")) != Some(true)
            && !raw_body_request(request)
        {
            return Err("a write is a JSON body from the page's own script");
        }
        Ok(())
    }

    pub fn write_refusal(&self, request: &HttpRequest, peer: IpAddr) -> Option<&'static str> {
        if let Err(reason) = self.check_loopback_page(request, peer) { return Some(reason); }
        let token = cookie_value(request.header("cookie"), "fleet_owner");
        if !self.authority.valid_owner_session(&token) {
            return Some("a write carries the owner's session cookie; sign in on your door first");
        }
        if !token_equal(request.header("x-fleet-page").unwrap_or(""), &self.write_token) {
            return Some("a write carries the token its page was drawn with; reload the page");
        }
        None
    }

    /// The LAN listener answers the signed-in owner only: `/auth?once=<code>` spends a handoff code from the door for
    /// a session on this name, and every other request without a live session is refused (401). `None`: go on.
    fn lan_gate<S: Read>(&self, target: &Target, request: &HttpRequest, body_stream: &mut S) -> Option<HttpResponse> {
        if target.path == "/auth" && request.method == "GET" {
            let code = target.query.get("once").and_then(Value::as_str).unwrap_or("");
            return Some(match self.authority.handoff_cookie(code).filter(|_| !code.is_empty()) {
                Some(cookie) => HttpResponse {
                    status: 302,
                    content_type: "text/plain; charset=utf-8".into(),
                    body: b"ok\n".to_vec(),
                    extra_headers: format!("Location: /\r\nSet-Cookie: {cookie}\r\n"),
                    head_only: false,
                },
                None => HttpResponse::plain(403, "expired, spent or invalid sign-in code"),
            });
        }
        if self.authority.valid_owner_session(&cookie_value(request.header("cookie"), "fleet_owner")) {
            return None;
        }
        drain_content_length(body_stream, request, self.settings.max_request_bytes);
        Some(HttpResponse::plain(
            401,
            "this console answers the signed-in owner only on the LAN: open a one-use link from your door \
             (/auth?once=<code>, minted by POST /api/owner/handoff)",
        ))
    }

    /// Whether this request comes from the hub itself, so a browser there draws the page: the loopback listener, or a
    /// tailnet listener reached from the hub's own tailnet address. Such a window is never an owner device (nobody looks
    /// it up); it only reads until an enrolled device approves it (http/window.rs). The socket's peer alone says so.
    fn drawn_on_hub(&self, listener: ListenerKind, peer: IpAddr) -> bool {
        match listener {
            ListenerKind::Loopback => is_loopback_peer(peer),
            ListenerKind::Tailnet | ListenerKind::TailnetTls => self.tailnet.as_ref().is_some_and(|d| d.bind_ip == peer),
            ListenerKind::Lan => false,
        }
    }

    fn owner_can_act(&self, listener: ListenerKind, peer: IpAddr, token: &str) -> bool {
        listener == ListenerKind::Loopback
            && is_loopback_peer(peer)
            && self.authority.valid_owner_session(token)
    }

    fn admitted(&self, addr: SocketAddr, listener: ListenerKind, request: &HttpRequest, serving_port: u16) -> bool {
        let Some(host) = request.header("host") else {
            return false;
        };
        let peer = normalize_ip(addr.ip());
        match listener {
            ListenerKind::Loopback => {
                is_loopback_peer(peer)
                    && (host_allowed(host, &self.settings.bind_host, serving_port)
                        || host_is_name(host, &self.settings.host_name, serving_port))
            }
            ListenerKind::Lan => {
                !self.settings.lan_name.is_empty() && crate::listen::is_lan_ip(peer)
                    && (host_is_name(host, &self.settings.lan_name, serving_port)
                        || self.lan_bind.is_some_and(|ip| host_allowed(host, &ip.to_string(), serving_port)))
            }
            ListenerKind::Tailnet | ListenerKind::TailnetTls => {
                if listener == ListenerKind::TailnetTls && (!self.settings.tls || self.settings.tls_port == 0) {
                    return false;
                }
                let Some(door) = &self.tailnet else {
                    return false;
                };
                let port = if listener == ListenerKind::TailnetTls { self.settings.tls_port } else { serving_port };
                let outside = listener == ListenerKind::TailnetTls
                    && crate::listen::host_is_outside(host, &self.tailnet_name, self.settings.tls_outside_port);
                // On 443 a browser sends the Host without its port; on any other TLS port that stays refused.
                let host = if listener == ListenerKind::TailnetTls { crate::listen::tls_host(host, port) } else { host.into() };
                let host = host.as_ref();
                if !door.allowed_peers.contains(&peer)
                    && (self.settings.owner_logins.is_empty()
                        || self.owner_device.is_none()
                        || !matches!(self.lookup_device(addr), Some(DeviceMatch::Verified(_))))
                {
                    return false;
                }
                let Some((name, _)) = split_host(host) else {
                    return false;
                };
                !is_loopback_name(&name)
                    && (outside
                        || host_allowed(host, &door.bind_host, port)
                        || host_is_name(host, &self.tailnet_name, port))
            }
        }
    }

    fn canonical_redirect(
        &self,
        request: &HttpRequest,
        listener: ListenerKind,
        peer: IpAddr,
    ) -> Option<String> {
        if listener != ListenerKind::Loopback
            || !is_loopback_peer(peer)
            || (request.method != "GET" && request.method != "HEAD")
        {
            return None;
        }
        let host = request.header("host")?;
        let (name, port) = split_host(host)?;
        let canonical = self.settings.canonical_name();
        if !is_loopback_name(&name) || name == canonical {
            return None;
        }
        // Cookies are host-only. Keep an existing session on its original loopback origin.
        if !self.settings.host_name.is_empty() && (!is_navigation(request.header("sec-fetch-mode"))
            || self.authority.valid_owner_session(&cookie_value(request.header("cookie"), "fleet_owner"))) {
            return None;
        }
        Some(format!(
            "http://{}:{}{}",
            host_printable(&canonical),
            port?,
            request.target
        ))
    }

    /// [`ChatPage::sweep_voice_recordings`], where a chat page is mounted.
    pub(crate) fn sweep_voice_recordings(&self) {
        if let Some(chat) = &self.chat {
            chat.sweep_voice_recordings();
        }
    }

    /// [`ChatPage::voice_stops`], where a chat page is mounted.
    pub(crate) fn voice_stops(&self) {
        if let Some(chat) = &self.chat {
            chat.voice_stops();
        }
    }

    /// Pre-warm the shared seat-records cache off-request when `console.warm_on_start` is enabled
    /// and a seat walk is bound, so the first `/team` or `/seats` request answers warm.
    pub fn warm_on_start(&self) {
        if !self.settings.warm_on_start {
            return;
        }
        // The first read of the landing log takes minutes on a long one, and a new front comes with every version: it
        // starts with the front, not with the first page somebody opens.
        let global = self.store.global_dir();
        let _ = self.fills.submit(Box::new(move || { let _ = crate::engine_lands::read(&global); }));
        // The first draw has its number.
        self.renew_unread();
        // /landed waits on the watch over the landing logs, a minute or more after a start: nobody waits for it.
        self.seed_landed();
        self.seed_home();
        if self.seat_walk.is_none() || self.settings.seats_ttl_s <= 0.0 {
            return;
        }
        if self.cache.get("seats", self.settings.seats_ttl_s).is_some() {
            return;
        }
        let (store, settings, seat_walk, cache) = (self.store.clone(), self.settings.clone(), self.seat_walk.clone(), Arc::clone(&self.cache));
        let (child_census, roster_sources) = (self.child_census.clone(), self.roster_sources.clone());
        // Every page that draws the agents answers from the last front's read, dated as read then, while this one reads.
        if let Some((last, at)) = kept_page(&store, KEPT_SEATS, KEPT_SEATS_MAX_AGE_S) {
            cache.put("seats".into(), last);
            if let Some(claim) = cache.claim_dated("seats", UtcTimestamp::from_unix_parts(at as i64, 0)) {
                submit_seats_fill(&self.fills, store, seat_walk, child_census, roster_sources, cache, Arc::clone(&self.metrics), claim);
            }
            return;
        }
        let _ = self.fills.submit(Box::new(move || {
            let _ = held_seats(&cache, &settings, &store, seat_walk.as_deref(), child_census.as_deref(), roster_sources.as_deref(), None);
        }));
    }

    /// A new front's first Home is the last front's, dated as read then, with this release's own facts; the tiles that
    /// can wait for the person are still read on the draw (home_work::fresh_tiles). The read behind it replaces it.
    fn seed_home(&self) {
        let Some(page) = page_by_key("home") else { return };
        if self.settings.effective_ttl_s(page.key, false) <= 0.0 { return; }
        let Some((mut data, at)) = kept_page(&self.store, KEPT_HOME, KEPT_SEATS_MAX_AGE_S) else { return };
        crate::home_work::own_facts(&self.store, &mut data.facts);
        if let Some(claim) = self.cache.seed(page.key, data, UtcTimestamp::from_unix_parts(at as i64, 0)) {
            self.spawn_background_fill(page, page.key.to_owned(), claim, String::new(), Map::new());
        }
    }

    /// Where nothing of /landed is held, hold the last whole read of it (the last front's kept file, or this
    /// release's own held read) and read it anew behind the page. With neither, nothing is held and the draw reads for itself.
    fn seed_landed(&self) {
        let Some(page) = page_by_key("landed") else { return };
        if self.settings.page_ttl_s(page.key) <= 0.0 || !self.cache.needs_seed(page.key) { return; }
        let (data, at) = match kept_page(&self.store, KEPT_LANDED, KEPT_LANDED_MAX_AGE_S) {
            Some((data, at)) => (data, Some(UtcTimestamp::from_unix_parts(at as i64, 0))),
            None => match self.cache.get(page.key, self.settings.page_ttl_s(page.key)) {
                Some((data, _)) => (data.into_inner(), None),
                None => return,
            },
        };
        let at = at.flatten();
        if let Some(claim) = self.cache.seed(page.key, data, at) {
            self.spawn_background_fill(page, page.key.to_owned(), claim, String::new(), Map::new());
        }
    }
}

enum Dispatch {
    Response(HttpResponse),
    Sse {
        /// The room asked for, and where in its agent's transcript the reader stands.
        of: (String, Option<u64>),
        head_only: bool,
        max_events: Option<usize>,
        /// A call reads it, and for as long as its window stands.
        call: Option<PostGate>,
    },
}

/// How often the stream of a call asks whether its window still stands.
const CALL_ASKED_EVERY: Duration = Duration::from_millis(500);

/// How often an open lane looks whether its agent wrote, and so the most often that draws the page again.
const FOLLOW_EVERY: Duration = Duration::from_secs(2);

/// How often a quiet stream checks that its reader is still there. The unit tests ask what a beat finds, not how far
/// apart two are.
const STREAM_BEAT: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

/// Where a page that another page took in went, with the words of its address the new page still reads.
fn moved_to(key: &str, query: &Map<String, Value>) -> Option<String> {
    let word = |k: &str| query.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (path, kept): (&str, &[&str]) = match key {
        "roster" | "team" => ("/seats", &["group", "state", "project", "q", "seat", "all"]),
        "quota" => ("/capacity", &["accounts_page", "history_page"]),
        "plan" => ("/work", &["page"]),
        // Pages that are gone: the old address leads to where the thing is read now.
        "utilization" | "progress" => ("/activity", &[]),
        // The machines are read on /nodes; the menu has always said Machines.
        "machines" => ("/nodes", &[]),
        // No land writes a check of its own any more; what landed and how main took it is on the Land record.
        "nodes" if word("tab") == Some("land") => ("/landed", &[]),
        // What landed is listed once, on the Land record.
        "signing" if word("tab") == Some("landed") => ("/landed", &[]),
        _ => return None,
    };
    let kept: Vec<String> = kept.iter().filter_map(|k| Some(format!("{k}={}", crate::pages_b2::qenc(word(k)?)))).collect();
    let mut params: Vec<String> = match key {
        "team" if ["group", "state", "q", "seat", "all"].iter().all(|k| word(k).is_none()) => vec!["tab=team".into()],
        "team" if word("group").is_none() => vec!["group=project".into()],
        "plan" => vec!["tab=take".into()],
        "utilization" => vec!["by=lanes".into()],
        "quota" if !kept.is_empty() => vec!["tab=accounts".into()],
        _ => Vec::new(),
    };
    params.extend(kept);
    Some(if params.is_empty() { path.to_owned() } else { format!("{path}?{}", params.join("&")) })
}

fn page_cache_key(page: &Page, arg: &str, query: &Map<String, Value>) -> String {
    if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) {
        return "seats".to_owned();
    }
    if page.key == "activity" {
        return "activity".to_owned();
    }
    if page.key == "chat" {
        let mut parts = vec![arg.to_owned()];
        for name in ["dms", "tab", "q", "unread", "all", "last", "full", "tome", "his"] {
            match query.get(name).and_then(Value::as_str) {
                Some(v) if !v.is_empty() => parts.push(format!("{name}={v}")),
                _ => {}
            }
        }
        return format!("chat:{}", parts.join("&"));
    }
    if page.key == "map" {
        return crate::map_page::cache_key(query);
    }
    // Every tab and list page of Signing draws from one reading (a named record is never held: `signing_fresh`).
    if page.key == "signing" {
        return "signing".to_owned();
    }
    if arg.is_empty() {
        page.key.to_owned()
    } else {
        format!("{}:{arg}", page.key)
    }
}

fn voice_turn_meta(request: &HttpRequest) -> VoiceTurnMeta {
    let num = |name: &str| request.header(name).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
    let text = |name: &str, cap: usize| {
        request
            .header(name)
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(cap)
            .collect::<String>()
    };
    VoiceTurnMeta {
        body_ms: 0,
        preroll_ms: num("x-fleet-voice-preroll-ms"),
        speech_ms: num("x-fleet-voice-speech-ms"),
        silence_ms: num("x-fleet-voice-silence-ms"),
        end_reason: text("x-fleet-voice-end-reason", 32),
        page: text("x-fleet-page", 128),
    }
}

/// The sound of a voice request, whole. More than `cap` is refused (413) on the declared length, before a byte is held. A
/// read that times out in the middle is a weak line and is waited out, [`VOICE_LINE_WAIT`] from the last byte on; a body
/// that ends early or stands still for longer is answered 408, and the page sends the same recording again.
fn voice_body<S: Read>(request: &HttpRequest, stream: &mut S, cap: usize, most: &str) -> Result<Vec<u8>, HttpResponse> {
    let refuse = |status, error: String| Err(HttpResponse::json(status, serde_json::json!({ "error": error })));
    let Some(size) = request.header("content-length").and_then(|x| x.parse::<usize>().ok()).filter(|size| *size <= cap) else {
        return refuse(413, format!("the audio body is required, and at most {most}"));
    };
    if size == 0 {
        return refuse(400, "an audio body is required".into());
    }
    let mut audio = vec![0u8; size];
    let (mut have, mut last) = (0, Instant::now());
    while have < size {
        match stream.read(&mut audio[have..]) {
            Ok(n) if n > 0 => (have, last) = (have + n, Instant::now()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) && last.elapsed() < VOICE_LINE_WAIT => {}
            _ => return refuse(408, format!("the recording did not arrive whole: {have} of {size} bytes")),
        }
    }
    Ok(audio)
}

fn raw_body_request(request: &HttpRequest) -> bool {
    let kind = match parse_target(&request.target).as_ref().map(|t| t.path.as_str()) {
        Some(VOICE_STT_PATH | VOICE_EOT_PATH) => "audio/",
        Some(CHAT_IMAGE_PATH) => "image/",
        _ => return false,
    };
    request.header("content-type").and_then(|v| v.split(';').next()).is_some_and(|v| v.trim().to_ascii_lowercase().starts_with(kind))
}

fn method_not_allowed_405() -> HttpResponse {
    HttpResponse {
        status: 405,
        content_type: "text/plain; charset=utf-8".into(),
        body: b"this address only reads: a write is made on your laptop's console (the phone's listener answers no write)\n".to_vec(),
        extra_headers: "Allow: GET, HEAD\r\n".into(),
        head_only: false,
    }
}

fn refusal_for_listener(
    listener: ListenerKind,
    peer: IpAddr,
    door: Option<&TailnetDoor>,
) -> &'static str {
    match listener {
        ListenerKind::Loopback | ListenerKind::Lan => "this console answers its own address only",
        ListenerKind::Tailnet | ListenerKind::TailnetTls => {
            if door.is_some_and(|d| d.allowed_peers.contains(&normalize_ip(peer))) {
                "this console answers its own address only"
            } else {
                "this console answers the owner's own devices only: console.tailnet_peers"
            }
        }
    }
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub extra_headers: String,
    pub head_only: bool,
}

impl HttpResponse {
    pub(crate) fn plain(status: u16, text: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".into(),
            body: format!("{text}\n").into_bytes(),
            extra_headers: String::new(),
            head_only: false,
        }
    }

    pub(crate) fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            body: serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
            extra_headers: String::new(),
            head_only: false,
        }
    }
}

pub(crate) fn write_http_response<S: Write>(
    stream: &mut S,
    response: HttpResponse,
    strict_door_headers: bool,
) -> io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let security = if strict_door_headers {
        "Referrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\n"
    } else {
        ""
    };
    let cache = if response.extra_headers.to_ascii_lowercase().contains("cache-control:") {
        ""
    } else {
        "Cache-Control: no-store\r\n"
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         {}X-Content-Type-Options: nosniff\r\n{}{}Connection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
        cache,
        security,
        response.extra_headers
    )?;
    if !response.head_only {
        stream.write_all(&response.body)?;
    }
    stream.flush()
}

pub(crate) enum HeadRead { Head { head: Vec<u8>, leftover: Vec<u8> }, TooLarge, Bad }

pub(crate) fn read_http_head<S: Read>(stream: &mut S, max_bytes: usize) -> io::Result<HeadRead> {
    let (mut bytes, mut chunk, limit) = (Vec::with_capacity(max_bytes.min(1024)), [0u8; 1024], max_bytes.saturating_add(1));
    loop {
        let want = limit.saturating_sub(bytes.len()).min(chunk.len());
        if want == 0 { return Ok(HeadRead::TooLarge); }
        let got = match stream.read(&mut chunk[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if got == 0 {
            return Ok(if bytes.is_empty() { HeadRead::Bad } else { HeadRead::Head { head: bytes, leftover: Vec::new() } });
        }
        let scan_from = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&chunk[..got]);
        if let Some(rel) = bytes[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let head_end = scan_from + rel + 4;
            if head_end > max_bytes { return Ok(HeadRead::TooLarge); }
            let leftover = bytes.split_off(head_end);
            return Ok(HeadRead::Head { head: bytes, leftover });
        }
        if bytes.len() > max_bytes { return Ok(HeadRead::TooLarge); }
    }
}

/// The seat read the `/seats` page holds under the `"seats"` page-cache key for `console.seats_ttl_s`, shared by
/// the other pages that read seats too (`/health`, cold/SWR fills of `/progress` and `/activity`, and
/// `home_work::read_home`'s cold fill). A cold miss computes the read once and fills the key, so the next `/seats`,
/// `/health`, `/progress`, `/activity` or `/` draw inside the TTL reuses it instead of walking the seats again.
/// Spawns the off-request refill of the `"seats"` cache key for `claim` (the claim [`held_seats`] took on a stale
/// entry): the console's fill pool through the same `spawn_background_fill` every other stale console page uses.
pub(crate) type SeatsRefill<'a> = dyn Fn(u64) + 'a;

/// The seat read the `/seats` page holds under the `"seats"` page-cache key for `console.seats_ttl_s`, shared by
/// the other pages that read seats too (`/health`, cold/SWR fills of `/progress` and `/activity`, and
/// `home_work::read_home`'s cold fill). A cold miss computes the read once and fills the key, so the next `/seats`,
/// `/health`, `/progress`, `/activity` or `/` draw inside the TTL reuses it instead of walking the seats again.
///
/// A held entry past `seats_ttl_s` is served stale and refilled off the request (stale-while-revalidate, the same
/// contract `PageCache::lookup` + `spawn_background_fill` give every other console page): the draw that lands on
/// the expiry answers from the held read at once instead of paying the synchronous 35-44 MB seat walk on its own
/// request thread. `refill` spawns that fill for the claim `lookup` returns; a caller that is itself an off-request
/// fill (no refill spawner: `None`) refreshes synchronously, and a claim already in flight (`claim` None) is
/// joined, never doubled.
pub(crate) fn held_seats(
    cache: &PageCache, settings: &ConsoleSettings,
    store: &BackingStore, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    refill: Option<&SeatsRefill<'_>>,
) -> Held {
    held_seats_tracking(cache, store, seat_walk, child_census, roster_sources, refill, None, settings.seats_ttl_s)
}

#[allow(clippy::too_many_arguments)]
fn held_seats_tracking(
    cache: &PageCache,
    store: &BackingStore, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    refill: Option<&SeatsRefill<'_>>, inline_cold: Option<&std::cell::Cell<bool>>,
    ttl_s: f64,
) -> Held {
    let mut writer = true;
    let mut cold_guard = None;
    {
        match cache.lookup_cold("seats", ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return held,
            ColdLookup::Stale { data, claim, .. } => match (claim, refill) {
                (Some(claim), Some(spawn)) => {
                    spawn(claim);
                    return data;
                }
                (Some(claim), None) => cache.cancel_fill("seats", claim),
                // No claim taken and no spawner: this caller is the in-flight refill itself (its `finish_fill`
                // commits what it returns; putting here would drop the claim and the fresh read with it).
                (None, None) => writer = false,
                (None, Some(_)) => return data,
            },
            ColdLookup::Lead(guard) => cold_guard = Some(guard),
            ColdLookup::Miss => if let Some(flag) = inline_cold { if ttl_s > 0.0 { flag.set(true); } },
        }
    }
    if cold_guard.is_some() { if let Some(flag) = inline_cold { if ttl_s > 0.0 { flag.set(true); } } }
    let fresh = Held::from(read_seats_unified(store, seat_walk, child_census, roster_sources));
    if let Some(guard) = cold_guard {
        guard.commit(fresh.clone());
    } else if writer {
        cache.put("seats".into(), fresh.clone());
    }
    fresh
}

const OLD_ORCA_CACHE_KEY: &str = "health:old_orca_daemons";
const HEALTH_READINGS_CACHE_KEY: &str = "health:ops_readings";

#[allow(clippy::too_many_arguments)]
fn submit_seats_fill(
    fills: &FillPool,
    store: BackingStore,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>,
    child_census: Option<Arc<dyn crate::seat_walk::ChildCensus>>,
    roster_sources: Option<Arc<crate::seat_walk::RosterSources>>,
    cache: Arc<PageCache>,
    metrics: Arc<PageMetrics>,
    claim: u64,
) {
    let cancel_cache = Arc::clone(&cache);
    let submitted = fills.submit(Box::new(move || {
        let mut guard = FillClaimGuard { cache: Arc::clone(&cache), key: "seats".to_owned(), claim, armed: true };
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let fresh = fleetd_infra::dutyio::spent("console:fill:seats", || read_seats_unified(
            &store,
            seat_walk.as_deref(),
            child_census.as_deref(),
            roster_sources.as_deref(),
        ));
        metrics.note_page_read("seats", fleetd_infra::proc::thread_read_delta(read_mark));
        let fresh = Held::from(fresh);
        let hidden = cache.has_hidden("seats").then(|| hide_unsigned(&fresh));
        cache.finish_fill_with_hidden("seats".to_owned(), claim, fresh, hidden);
        guard.armed = false;
    }));
    if !submitted {
        cancel_cache.cancel_fill("seats", claim);
    }
}

type EmbedRefill<'a> = dyn Fn(&'static str, u64, Option<Held>) + 'a;

fn pack_chart(chart: Value) -> PageData {
    PageData { state: "ok".into(), sources: Vec::new(), facts: chart.as_object().cloned().unwrap_or_default() }
}

fn pack_old_orca_report(report: Option<Value>) -> PageData {
    let mut facts = Map::new();
    if let Some(r) = report {
        facts.insert("report".into(), r);
    }
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

fn pack_health_readings(host: Vec<Value>, release: Vec<Value>) -> PageData {
    let mut facts = Map::new();
    facts.insert("host_readings".into(), Value::Array(host));
    facts.insert("release_readings".into(), Value::Array(release));
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

fn read_health_ops_readings_fresh(store: &BackingStore, live: &crate::live::LiveSources, seats: Option<&PageData>) -> (Vec<Value>, Vec<Value>) {
    let src = crate::ops_readings::Sources::live(&store.global_dir());
    let now = crate::cache::now_unix_s();
    let host = crate::ops_readings::read_health_readings(&src, live.op.as_ref(), now);
    let release = crate::ops_readings::read_release_readings(&src, seats, now);
    (host, release)
}

/// One of `/health`'s held embeds filled for `claim` on the fill pool: the old-orca walk (`key == OLD_ORCA_CACHE_KEY`)
/// or the ops readings, under its own key, its own read metric, the claim retired whether the fill ran or not.
#[allow(clippy::too_many_arguments)]
fn submit_embed_fill(
    fills: &FillPool, key: &'static str, store: BackingStore, live: crate::live::LiveSources,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>, cache: Arc<PageCache>, metrics: Arc<PageMetrics>,
    seats: Option<Held>, claim: u64,
) {
    let cancel_cache = Arc::clone(&cache);
    let submitted = fills.submit(Box::new(move || {
        let mut guard = FillClaimGuard { cache: Arc::clone(&cache), key: key.to_owned(), claim, armed: true };
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let fresh = if key == OLD_ORCA_CACHE_KEY {
            seat_walk.as_deref().map(|walk| pack_old_orca_report(store.read_old_orca_daemons(walk))).unwrap_or_else(|| pack_old_orca_report(None))
        } else {
            let (host, release) = fleetd_infra::dutyio::spent("console:fill:health_ops_readings", || {
                read_health_ops_readings_fresh(&store, &live, seats.as_deref())
            });
            pack_health_readings(host, release)
        };
        metrics.note_page_read(key, fleetd_infra::proc::thread_read_delta(read_mark));
        cache.finish_fill(key.to_owned(), claim, fresh);
        guard.armed = false;
    }));
    if !submitted {
        cancel_cache.cancel_fill(key, claim);
    }
}

#[allow(clippy::too_many_arguments)]
fn held_embed(
    cache: &PageCache, key: &'static str, ttl_s: f64, read_now: impl FnOnce() -> PageData,
    refill: Option<&EmbedRefill<'_>>, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> PageData {
    let (mut writer, mut lead) = (true, None);
    if ttl_s > 0.0 {
        match cache.lookup_cold(key, ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return held.into_inner(),
            ColdLookup::Stale { data, claim, .. } => match (claim, refill) {
                (Some(claim), Some(spawn)) => { spawn(key, claim, seats); return data.into_inner(); }
                (Some(claim), None) => cache.cancel_fill(key, claim),
                // This caller is the in-flight refill itself; putting here would drop the claim with it.
                (None, None) => writer = false,
                (None, Some(_)) => return data.into_inner(),
            },
            ColdLookup::Lead(guard) => lead = Some(guard),
            ColdLookup::Miss => if let Some(flag) = cold { flag.set(true) },
        }
    }
    if let Some(flag) = cold { if lead.is_some() { flag.set(true); } }
    let fresh = read_now();
    match lead {
        Some(guard) => { guard.commit(fresh.clone()); fresh }
        // No claim and no spawner: this caller is the in-flight refill, whose own finish_fill commits it.
        None if writer => { cache.put(key.to_owned(), fresh.clone()); fresh }
        None => fresh,
    }
}

fn held_old_orca_daemons(
    cache: &PageCache, ttl_s: f64, store: &BackingStore, walk: &dyn crate::seat_walk::SeatWalk,
    refill: Option<&EmbedRefill<'_>>, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> Value {
    held_embed(cache, OLD_ORCA_CACHE_KEY, ttl_s, || pack_old_orca_report(store.read_old_orca_daemons(walk)), refill, seats, cold)
        .facts.remove("report")
        .unwrap_or(Value::Null)
}

fn held_health_readings(
    cache: &PageCache, ttl_s: f64, store: &BackingStore, live: &crate::live::LiveSources, seats: Option<&Held>,
    refill: Option<&EmbedRefill<'_>>, cold: Option<&std::cell::Cell<bool>>,
) -> (Vec<Value>, Vec<Value>) {
    let mut held = held_embed(cache, HEALTH_READINGS_CACHE_KEY, ttl_s,
        || { let (host, release) = read_health_ops_readings_fresh(store, live, seats.map(|h| &**h)); pack_health_readings(host, release) },
        refill, seats.map(|h| h.clone_held()), cold);
    let mut take = |k: &str| held.facts.remove(k).and_then(|v| v.as_array().cloned()).unwrap_or_default();
    (take("host_readings"), take("release_readings"))
}

/// Project `seats.facts["records"]` down to the fields [`crate::health_page`]
/// and `/health?format=json` consumers read (`seat`, `state`, `status`, `reason`, `notary`, `claims`).
/// Keeps `/health` HTML identical and preserves each seat's live state reason while dropping ~750 KB
/// of per-seat `traits`/`dots`/`launch_env`/`processes`/`mood` from `/health?format=json`.
pub(crate) fn project_health_ops_records(records: &Value) -> Value {
    let Some(arr) = records.as_array() else {
        return records.clone();
    };
    let slim: Vec<Value> = arr
        .iter()
        .map(|row| {
            let Some(obj) = row.as_object() else {
                return row.clone();
            };
            let mut out = Map::new();
            for k in ["seat", "state", "status", "reason", "notary", "claims"] {
                if let Some(v) = obj.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            Value::Object(out)
        })
        .collect();
    Value::Array(slim)
}

/// fleetd's health as /health and Home both say it: the front's gauges, the seats still on an old Orca daemon,
/// and the daily keyed-post durability audit.
#[allow(clippy::too_many_arguments)]
fn read_front_health(
    store: &BackingStore, settings: &ConsoleSettings, gauges: Option<&dyn FrontHealth>, metrics: &PageMetrics,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>, cache: &PageCache, refill: Option<&EmbedRefill<'_>>,
    held_ttl_s: f64, seats: Option<Held>, cold: Option<&std::cell::Cell<bool>>,
) -> PageData {
    let mut page = crate::health::read(gauges, metrics, settings);
    let report = seat_walk.map(|walk| held_old_orca_daemons(cache, held_ttl_s, store, walk, refill, seats, cold));
    if let Some(report) = report.filter(|r| !r.is_null()) {
        crate::health::attach_old_orca_daemons(&mut page, report);
    }
    let key_audit = crate::health::read_chat_key_audit(store.root(), crate::cache::now_unix_s());
    crate::health::attach_chat_key_audit(&mut page, key_audit);
    page
}

#[allow(clippy::too_many_arguments)]
fn read_page_data(
    store: &BackingStore, settings: &ConsoleSettings,
    chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, front_health: Option<&dyn FrontHealth>,
    metrics: &PageMetrics, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    tasks: Option<&crate::home_work::TaskRows>,
    due_truth: Option<&crate::home_work::TaskRows>,
    task_health: Option<&crate::home_work::TaskHealth>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    live: &crate::live::LiveSources, cache: &PageCache, embed_refill: &EmbedRefill<'_>, refill: Option<&SeatsRefill<'_>>,
    inline_cold: Option<&std::cell::Cell<bool>>,
    page: &Page, arg: &str, query: &Map<String, Value>,
) -> PageData {
    match page.key {
        "activity" => {
            let mut data = crate::activity_page::read(chat, &store.global_path(""), store.root());
            // Who works is laid over from the agents' read already held; this page never waits for a walk. With none
            // bound there is only the records' own read, which waits for nothing.
            let held = match cache.lookup("seats", settings.seats_ttl_s) {
                crate::cache::CacheLookup::Fresh(held, _) => Some(held),
                crate::cache::CacheLookup::Stale { data, claim, .. } => {
                    if let Some(claim) = claim {
                        match refill { Some(spawn) => spawn(claim), None => cache.cancel_fill("seats", claim) }
                    }
                    Some(data)
                }
                crate::cache::CacheLookup::Miss => None,
            };
            let seats = held.or_else(|| (seat_walk.is_none() && store.root().join("seats").is_dir())
                .then(|| held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill)));
            if let Some(seats) = seats {
                crate::activity_page::overlay_live_seats(&mut data, &seats);
                if let Some(at) = seats.facts.get("kept_at") { data.facts.insert("kept_at".into(), at.clone()); }
            }
            data
        }
        "home" => {
            let front = read_front_health(store, settings, front_health, metrics, seat_walk, cache, None, settings.seats_ttl_s, None, None);
            let data = crate::home_work::read_home(
                store, settings, chat, decisions, seat_walk, child_census, roster_sources, tasks, task_health, live, cache, refill, front,
            );
            keep_page(store, KEPT_HOME, data.clone());
            data
        }
        "rainbow-compact" => crate::estate_readers::read_compact(store, settings, live.op.as_ref()),
        "guards" => crate::estate_readers::read_guards(store, decisions, live.op.as_ref()),
        "choices" => crate::choices_page::read(decisions, query),
        "work" => {
            let mut data = crate::live::read("work", live, settings, query)
                .unwrap_or_else(|| crate::home_work::read_work(tasks, settings));
            let global = decisions.map(|d| d.global_dir().to_path_buf()).unwrap_or_else(|| store.global_dir());
            data.facts.insert("veto".into(), crate::veto::read_list(&global));
            if let Some(th) = task_health {
                data.facts.insert("task_health".into(), crate::work_page::health_fact(th));
            }
            data
        }
        "burndown" => {
            let mut data = store.read_page(page, query);
            if let Some(th) = task_health {
                data.facts.insert("task_health".into(), crate::work_page::health_fact(th));
            }
            data
        }
        "capacity" => match crate::registry::served_page("quota") {
            Some(quota) => crate::live::capacity_supply(store.read_page(quota, &Map::new())),
            None => store.read_page(page, query),
        },
        "configs" => {
            let mut data = store.read_page(page, query);
            if data.state == "ok" { data.facts.insert("precompute".into(), crate::estate_readers::read_quota_precompute(store)); }
            data
        }
        "due-truth" => crate::due_truth::read(due_truth, settings),
        "projects" => crate::projects::read(store, settings, tasks, task_health, live, page, query),
        "signing" => crate::live::signing(store.read_signing_with_query(query), live),
        "chat" => match chat {
            Some(chat) => {
                let (status, data) = chat.read(arg, query, settings);
                let mut facts = data.as_object().cloned().unwrap_or_default();
                facts.insert("status".into(), Value::from(status));
                PageData { state: "ok".into(), sources: Vec::new(), facts }
            }
            None => store.read_page(page, query),
        },
        "on-you" => match decisions {
            Some(d) => d.read_on_you(settings),
            None => store.read_page(page, query),
        },
        "health" => {
            let held_ttl_s = settings.effective_ttl_s("seats", true);
            let seats_have = seat_walk.is_some() || store.root().join("seats").is_dir();
            let seats = seats_have.then(|| held_seats_tracking(cache, store, seat_walk, child_census, roster_sources, refill, inline_cold, held_ttl_s));
            let seats_held = seats.as_ref().map(Held::clone_held);
            let (host_readings, release_readings) = held_health_readings(cache, held_ttl_s, store, live, seats_held.as_ref(), Some(&embed_refill), inline_cold);
            let seat_data = seats.map(Held::into_inner).unwrap_or_else(|| PageData::ready(Vec::new(), Map::new()));
            let mut page = read_front_health(store, settings, front_health, metrics, seat_walk, cache, Some(&embed_refill), held_ttl_s, seats_held, inline_cold);
            if seats_have {
                crate::health_page::attach_ops(store, &mut page, &seat_data);
                if let Some(at) = seat_data.facts.get("kept_at") { page.facts.insert("kept_at".into(), at.clone()); }
            }
            page.facts.insert("host_readings".into(), Value::Array(host_readings));
            page.facts.insert("release_readings".into(), Value::Array(release_readings));
            page
        }
        // The landing systems answer one question here and one nowhere else: what landed, and how main took it.
        // (`live::read("landed", ..)` was asked here and never answered: live.rs has no "landed" arm.)
        "landed" => {
            let mut data = store.read_page(page, query);
            let src = crate::ops_readings::Sources::live(&store.global_dir());
            let listed = data.facts.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let (readings, answered) = crate::ops_readings::read_land_readings(&src, live.op.as_ref(), crate::cache::now_unix_s(), listed);
            data.facts.insert("land_readings".into(), Value::Array(readings));
            data.facts.insert("flow".into(), crate::land_flow::read(&store.global_dir(), crate::cache::now_unix_s() as i64));
            // A read the landing systems did not answer gives way to the last whole one, which says when it was read.
            if answered && data.state == "ok" && !data.sources.iter().any(|s| s.why.as_deref() == Some(crate::engine_lands::STILL_READING)) {
                keep_page(store, KEPT_LANDED, data.clone());
                return data;
            }
            kept_page(store, KEPT_LANDED, KEPT_LANDED_MAX_AGE_S).map_or(data, |(kept, _)| kept)
        }
        "roster" | "seats" | "team" => read_seats_unified(store, seat_walk, child_census, roster_sources),
        _ if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) => {
            read_seats_unified(store, seat_walk, child_census, roster_sources)
        }
        key => crate::live::read(key, live, settings, query).unwrap_or_else(|| store.read_page(page, query)),
    }
}

pub fn read_seats_unified(
    store: &BackingStore,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>,
    roster_sources: Option<&crate::seat_walk::RosterSources>,
) -> PageData {
    let began = std::time::Instant::now();
    let read_from = fleetd_infra::proc::thread_read_bytes();
    let mut laps: Vec<String> = Vec::new();
    let mut lap = |part: &'static str| {
        let read = read_from.zip(fleetd_infra::proc::thread_read_bytes()).map_or(String::new(), |(from, to)| format!(" {:.1} MiB", to.saturating_sub(from) as f64 / 1_048_576.0));
        laps.push(format!("{part} {:.1} s{read}", began.elapsed().as_secs_f64()));
    };
    // A new front takes the rule readings of unchanged transcripts from the last one's kept read,
    // once per kept-file stamp (never re-reading the same file on every refill when there are no rules).
    if roster_sources.is_some() && !crate::roster::rules_held() {
        let kept_path = store.global_path(KEPT_SEATS);
        let stamp = fleetd_infra::filecache::FileStamp::of_file(&kept_path);
        if let Some(st) = stamp {
            if !kept_rules_seen(&kept_path, st) {
                if let Some(kept) = read_kept(store, KEPT_SEATS).as_ref().and_then(|data| data.facts.get("rules_read")) {
                    crate::roster::hold_kept_rules(kept);
                }
                remember_kept_rules(kept_path, st);
            }
        }
    }
    // The notary reads the seats' logs and nothing of the records, so it runs beside the walk and the roster.
    let (mut data, signing_seats) = std::thread::scope(|scope| {
        let notary = std::thread::Builder::new()
            .name("signing-seats-first".into())
            .spawn_scoped(scope, || fleetd_infra::dutyio::fold("signing-seats-first", || store.read_signing_seats_if_bound()));
        let (mut data, census) = store.read_seats_with_walk(seat_walk);
        lap("records and walk");
        if let Some(rs) = roster_sources {
            crate::roster::enrich_roster(&mut data, store.root(), rs, census.as_ref(), child_census);
        } else {
            crate::roster::enrich_team(&mut data, census.as_ref(), child_census, None, None);
        }
        lap("roster");
        let signing_seats = match notary {
            Ok(running) => running.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Err(_) => store.read_signing_seats_if_bound(),
        };
        (data, signing_seats)
    });
    let store_global = store.global_dir();
    let old_s = roster_sources.and_then(|r| r.settings.number("mood.old_s").ok());
    crate::roster::enrich_mood(&mut data, store.root(), &store_global, old_s);
    lap("mood");
    store.enrich_said(&mut data, None, false);
    lap("said");
    let readiness_global = roster_sources
        .map(|r| r.global_dir.as_path())
        .or_else(|| seat_walk.and_then(|w| w.global_dir()))
        .unwrap_or(store_global.as_path());
    crate::seats_readiness::enrich_readiness(
        &mut data,
        readiness_global,
        roster_sources.map(|r| &*r.settings as &dyn fleetd_seats::host::Settings),
    );
    lap("readiness");
    if !data.facts.contains_key("notary") {
        if let Some(seats_doc) = signing_seats {
            if seats_doc.get("state").and_then(Value::as_str) == Some("ok") {
                let lines: Vec<Value> = seats_doc
                    .get("rows")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|row| {
                        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("");
                        let rc = row.get("rc").and_then(Value::as_i64);
                        let line = crate::backing::notary_summary_line(row);
                        serde_json::json!({"seat": seat, "rc": rc, "line": line})
                    })
                    .collect();
                if !lines.is_empty() {
                    data.facts.insert("notary".into(), serde_json::json!({"lines": lines}));
                }
            } else {
                let why = seats_doc
                    .get("why")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("seat notary unread");
                data.facts.insert("notary".into(), serde_json::json!({"why": why}));
            }
        }
    }
    lap("notary");
    // A slow read says where its time went and what it read: the seconds gone and the bytes read when each part ended.
    if began.elapsed().as_secs_f64() > 5.0 { eprintln!("console: the agents were read slowly, what was gone at the end of each part: {}", laps.join(", ")); }
    if seat_walk.is_some() && data.state == "ok" {
        let mut kept = data.clone();
        kept.facts.insert("rules_read".into(), crate::roster::rules_kept());
        keep_page(store, KEPT_SEATS, kept);
        let kept_path = store.global_path(KEPT_SEATS);
        if let Some(st) = fleetd_infra::filecache::FileStamp::of_file(&kept_path) {
            remember_kept_rules(kept_path, st);
        }
    }
    data
}

/// Where the last read of a slow page is kept for the next front, and how old it may be to be shown.
const KEPT_SEATS: &str = ".state/console-seats-last.json";
const KEPT_SEATS_MAX_AGE_S: f64 = 3600.0;
const KEPT_HOME: &str = ".state/console-home-last.json";
const KEPT_LANDED: &str = ".state/console-landed-last.json";
const KEPT_LANDED_MAX_AGE_S: f64 = 86_400.0;
const KEPT_MAX_BYTES: usize = 8 << 20;
const KEPT_RULES_SEEN_MAX: usize = 64;

static KEPT_RULES_SEEN: std::sync::OnceLock<std::sync::Mutex<Vec<(std::path::PathBuf, fleetd_infra::filecache::FileStamp)>>> =
    std::sync::OnceLock::new();

fn kept_rules_seen_store() -> &'static std::sync::Mutex<Vec<(std::path::PathBuf, fleetd_infra::filecache::FileStamp)>> {
    KEPT_RULES_SEEN.get_or_init(|| {
        std::sync::Mutex::new(Vec::new())
    })
}

fn kept_rules_seen(path: &std::path::Path, stamp: fleetd_infra::filecache::FileStamp) -> bool {
    kept_rules_seen_store().lock().is_ok_and(|g| g.iter().any(|(p, s)| p == path && *s == stamp))
}

fn remember_kept_rules(path: std::path::PathBuf, stamp: fleetd_infra::filecache::FileStamp) {
    if let Ok(mut g) = kept_rules_seen_store().lock() {
        fleetd_infra::filecache::hold_newest(&mut g, KEPT_RULES_SEEN_MAX, (path, stamp), |a, b| a.0 == b.0);
    }
}

/// Keep what was just read, the agents' words in it, for his eyes only. A file that cannot be written costs the next front
/// its quick first answers and nothing else.
// writes: fleet's own
fn keep_page(store: &BackingStore, file: &str, mut kept: PageData) {
    // Once a minute is enough for the next front; an open page reads far oftener.
    let path = store.global_path(file);
    if std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() < 60)) { return; }
    // A read laid over the last front's agents keeps their older date.
    kept.facts.entry("kept_at").or_insert_with(|| Value::from(crate::cache::now_unix_s()));
    let Ok(bytes) = serde_json::to_vec(&kept) else { return };
    if bytes.len() > KEPT_MAX_BYTES {
        eprintln!("console: {file} was not kept: {} bytes", bytes.len());
    } else if let Err(why) = crate::owner_writes::write_atomic_raw(&path, &bytes, 0o600) {
        eprintln!("console: {file} was not kept: {why}");
    }
}

/// A kept file whole, at any age.
fn read_kept(store: &BackingStore, file: &str) -> Option<PageData> {
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&store.global_path(file), KEPT_MAX_BYTES as u64, false).ok()?;
    serde_json::from_slice(&bytes).ok().filter(|_| !cut)
}

/// The last front's read, marked "kept_at"; none where the file is absent, too big, unreadable or too old.
/// It is for drawing: an act on an agent's state reads the state itself.
fn kept_page(store: &BackingStore, file: &str, max_age_s: f64) -> Option<(PageData, f64)> {
    let mut data = read_kept(store, file)?;
    data.facts.remove("rules_read");
    let at = data.facts.get("kept_at")?.as_f64().filter(|at| (0.0..=max_age_s).contains(&(crate::cache::now_unix_s() - at)))?;
    Some((data, at))
}

/// Strip words from a held page read for an unsigned viewer.
/// Shares the original `Arc<PageData>` when nothing changed so no extra memory is held.
fn hide_unsigned(held: &Held) -> (Held, bool) {
    let mut copy = PageData::clone(held);
    if crate::signed::hide(&mut copy) { (Held::from(copy), true) } else { (held.clone(), false) }
}

/// What a page's read is asked with.
fn held_query<'a>(page: &Page, query: &'a Map<String, Value>) -> std::borrow::Cow<'a, Map<String, Value>> {
    // /landed is drawn from one read: its words pick rows out of it, and are no read of their own.
    if page.key == "landed" { return std::borrow::Cow::Owned(Map::new()); }
    std::borrow::Cow::Borrowed(query)
}

/// Frees the one walk of the unread rooms when its job ends, or is never run.
struct Walking(Arc<Mutex<UnreadCache>>);
impl Drop for Walking {
    fn drop(&mut self) {
        let mut st = self.0.lock().unwrap_or_else(|p| p.into_inner());
        st.filling = false;
        st.walked.notify_all();
    }
}

struct HomeDraw { began: Instant, cpu: Option<std::time::Duration>, laps: Vec<(&'static str, u128)> }
impl HomeDraw {
    fn lap(&mut self, part: &'static str) { self.laps.push((part, self.began.elapsed().as_millis())); }
}
impl Drop for HomeDraw {
    fn drop(&mut self) {
        let ms = self.began.elapsed().as_millis();
        if ms <= 200 { return; }
        // Little CPU beside a long wall is a wait, for a lock or a processor.
        let cpu = self.cpu.zip(fleetd_infra::time::thread_cpu()).map(|(a, b)| b.saturating_sub(a).as_millis());
        eprintln!("console: Home's draw took {ms} ms, CPU ms {cpu:?}, ms at the end of each: {:?}", self.laps);
    }
}

struct FillClaimGuard { cache: Arc<PageCache>, key: String, claim: u64, armed: bool }
impl Drop for FillClaimGuard {
    fn drop(&mut self) { if self.armed { self.cache.cancel_fill(&self.key, self.claim); } }
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: BTreeMap<String, String>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

pub(crate) fn parse_http_request(bytes: &[u8]) -> Result<HttpRequest, ()> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or(())?;
    if first.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(());
    }
    let parts = first.split(' ').collect::<Vec<_>>();
    if parts.len() != 3 || parts[2] != "HTTP/1.1" {
        return Err(());
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(());
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let clean = value.trim().to_owned();
        if matches!(key.as_str(), "origin" | "cookie" | "sec-fetch-site" | "content-length" | "content-type" | "x-fleet-page" | "x-fleet-device") && headers.contains_key(&key) {
            return Err(());
        }
        if key == "host" && headers.contains_key("host") && headers.get("host") != Some(&clean) {
            headers.insert("host".into(), String::new());
        } else {
            headers.insert(key, clean);
        }
    }
    if !headers.contains_key("host") {
        return Err(());
    }
    Ok(HttpRequest {
        method: parts[0].to_owned(),
        target: parts[1].to_owned(),
        headers,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub path: String,
    pub query: Map<String, Value>,
}

pub(crate) fn parse_target(input: &str) -> Option<Target> {
    if !input.starts_with('/') || input.starts_with("//") || input.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let (path_raw, query_raw) = input.split_once('?').unwrap_or((input, ""));
    let path = url_decode(path_raw);
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut query = Map::new();
    for pair in query_raw.split('&').filter(|x| !x.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(url_decode(key), Value::String(url_decode(value)));
    }
    Some(Target { path, query })
}

pub(crate) fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hi = hex_value(bytes[at + 1]);
            let lo = hex_value(bytes[at + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                at += 3;
                continue;
            }
        }
        out.push(if bytes[at] == b'+' { b' ' } else { bytes[at] });
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn cookie_value(cookie: Option<&str>, wanted: &str) -> String {
    for part in cookie.unwrap_or("").split(';') {
        if let Some((key, value)) = part.trim().split_once('=') {
            if key == wanted {
                return value.trim().to_owned();
            }
        }
    }
    String::new()
}

/// A cookie emitted on the listener a stream arrived on.
pub(super) fn cookie_for_listener(cookie: &str, listener: ListenerKind) -> String {
    if listener == ListenerKind::TailnetTls && !cookie.contains("; Secure") {
        format!("{cookie}; Secure")
    } else {
        cookie.to_owned()
    }
}

fn drain_content_length<S: Read>(stream: &mut S, request: &HttpRequest, max_bytes: usize) {
    if let Some(size) = request
        .header("content-length")
        .and_then(|x| x.parse::<usize>().ok())
    {
        let to_read = size.min(max_bytes);
        if to_read > 0 {
            let mut buf = vec![0u8; to_read];
            let _ = stream.read_exact(&mut buf);
        }
    }
}

fn drain_bounded<S: Read>(stream: &mut S, max_bytes: usize) {
    let mut buf = [0u8; 512];
    let mut left = max_bytes;
    while left > 0 {
        let want = left.min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => left = left.saturating_sub(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Constant-time token equality.
pub(crate) fn token_equal(got: &str, expected: &str) -> bool {
    let a = got.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod call_tests;

#[cfg(test)]
#[test]
fn tailnet_host_port_tracks_the_serving_transport() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    struct ReadOnly;
    impl OwnerAuthority for ReadOnly {
        fn valid_owner_session(&self, _: &str) -> bool { false }
    }
    impl DomainWrite for ReadOnly {
        fn write(&self, _: &str, _: Value) -> Result<WriteOutcome, WriteError> { panic!("GET must not write") }
    }
    let root = std::env::temp_dir().join(format!("g5-port-pair-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
    let encrypted = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = plain.local_addr().unwrap();
    let https = encrypted.local_addr().unwrap();
    let settings = ConsoleSettings {
        port: http.port(), tls: true, tls_port: https.port(),
        tailnet_bind: "100.64.0.0".into(), tailnet_peers: ["100.64.0.0".parse().unwrap()].into(),
        ..Default::default()
    };
    let mut console = Console::try_new(root.clone(), settings, None, Arc::new(ReadOnly), Arc::new(ReadOnly)).unwrap();
    // Model the configured test phone on loopback only in this fixture. No owner, cookies or writes.
    console.tailnet.as_mut().unwrap().allowed_peers.insert(http.ip());
    let console = Arc::new(console);
    let cert = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls-14000b-cert.pem");
    let key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls-14000b-key.pem");
    let server = crate::TlsMaterial::read(cert, key).unwrap().server_config().unwrap();
    let _plain = crate::start_console_http(plain, Arc::clone(&console), ListenerKind::Tailnet).unwrap();
    let _encrypted = crate::start_console_tls_http(encrypted, console, ListenerKind::TailnetTls, server).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(include_bytes!("../tests/fixtures/tls-14000b-ca.pem")).unwrap()).unwrap();
    let config = Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
    fn get(mut stream: impl Read + Write, port: u16) -> u16 {
        write!(stream, "GET /health?format=json HTTP/1.1\r\nHost: 100.64.0.0:{port}\r\nConnection: close\r\n\r\n").unwrap();
        stream.flush().unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
    let connect = |addr| {
        let timeout = Duration::from_secs(5);
        let s = TcpStream::connect_timeout(&addr, timeout).unwrap();
        s.set_read_timeout(Some(timeout)).unwrap();
        s.set_write_timeout(Some(timeout)).unwrap();
        s
    };
    let tls = || {
        let client = rustls::ClientConnection::new(Arc::clone(&config), ServerName::try_from("localhost").unwrap()).unwrap();
        rustls::StreamOwned::new(client, connect(https))
    };
    let statuses = [get(connect(http), http.port()), get(connect(http), https.port()),
                    get(tls(), https.port()), get(tls(), http.port())];
    _encrypted.stop();
    _plain.stop();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(statuses, [200, 403, 200, 403], "HTTP and HTTPS must each accept only their own Host port");
}

fn waits_chat_dir(global: &Path, chat: Option<&crate::chat::ChatPage>) -> PathBuf {
    chat.map(|c| c.chat_dir().to_path_buf())
        .unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(global, None).0)
}

#[cfg(test)]
mod eintr_tests {
    use super::*;

    struct EintrOnceReader {
        interrupted: bool,
        rest: &'static [u8],
        pos: usize,
    }

    impl EintrOnceReader {
        fn new(rest: &'static [u8]) -> Self {
            Self { interrupted: false, rest, pos: 0 }
        }
    }

    impl Read for EintrOnceReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let avail = &self.rest[self.pos..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_http_head_retries_eintr() {
        let mut r = EintrOnceReader::new(b"GET / HTTP/1.1\r\nHost: x\r\n\r\nbody");
        match read_http_head(&mut r, 1024).expect("read_http_head must retry EINTR") {
            HeadRead::Head { head, leftover } => {
                assert_eq!(head, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
                assert_eq!(leftover, b"body");
            }
            HeadRead::TooLarge | HeadRead::Bad => panic!("expected parsed head"),
        }
    }

    #[test]
    fn drain_bounded_retries_eintr() {
        let mut r = EintrOnceReader::new(b"0123456789abcdef");
        drain_bounded(&mut r, 16);
        assert_eq!(r.pos, 16, "drain_bounded must retry EINTR and drain all bytes");
    }

    #[test]
    fn waits_chat_dir_resolves_split_root_front_chat_store() {
        let root = std::env::temp_dir().join(format!("g5-waits-chatdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let front_chat = root.join("fleetd-front").join("chat");
        std::fs::create_dir_all(&front_chat).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        assert_eq!(waits_chat_dir(&root, None), front_chat);
        let mounted = crate::chat::ChatPage::new(&front_chat, &root);
        assert_eq!(waits_chat_dir(&root, Some(&mounted)), front_chat);
        let _ = std::fs::remove_dir_all(&root);
    }
}
