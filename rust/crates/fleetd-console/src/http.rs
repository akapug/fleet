//! Bounded HTTP/1.1 console surface, SSE sensor stream, fragment parts, and write admission.

use crate::backing::{BackingStore, PageData, ReadLimits};
use crate::chat::{ChatPage, UnreadCache, UnreadSummary, VoiceTurnMeta};
use crate::decisions::DecisionStore;
use crate::cache::{
    over_budget, page_weight, ColdLookup, FillPool, PageCache, PageMetrics, PostWriteInvalidator,
};
use crate::health::FrontHealth;
use crate::listen::{
    host_allowed, host_is_name, is_local_name, is_navigation, host_printable, is_loopback_name, is_loopback_peer, normalize_ip, split_host,
    validate_tailnet_door, ConnectionLimiter, ListenerKind, TailnetDoor,
};
use crate::registry::{page_by_key, Page, ACTUATOR_ROUTES, EXPERT_ROUTES, MODEL_ROUTES};
use crate::render::{
    make_read_only, render_html_with_meta, sign_in_card, signed_in_line, Entry, render_json_envelope, render_part_html,
    shipped_js, RenderOptions, ShellMeta, Stamp,
};
use crate::settings::ConsoleSettings;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};

mod device;
mod window;
pub use device::{unidentified, DeviceMatch, OwnerDevice};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const WALK_HEADER: &str = "x-fleet-walk";
pub const GAUGE_HEADER: &str = "x-fleet-gauge";

pub trait OwnerAuthority: Send + Sync {
    /// Whether the `fleet_owner` cookie's token is a live owner session. There is no
    /// implicit or default identity; an absent or invalid token is always `false`.
    fn valid_owner_session(&self, token: &str) -> bool;
    fn device_controls(&self, _page_key: &str) -> Option<String> { None }
    fn device_read(&self, _path: &str, _param: &str) -> Result<Value, (u16, String)> {
        Err((404, "no such page".into()))
    }
    fn sign_out_device(&self, _token: &str) -> Option<String> { None }
    fn mint_device_cookie(&self, _binding: &str) -> Option<String> { None }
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
    owner_device: Option<device::Lookup>,
    windows: crate::sessions::windows::Windows,
    window_changes: Mutex<()>,
    lan_bind: Option<IpAddr>,
    store: BackingStore,
    cache: Arc<PageCache>,
    fills: FillPool,
    metrics: Arc<PageMetrics>,
    limiter: Arc<ConnectionLimiter>,
    authority: Arc<dyn OwnerAuthority>,
    writer: Arc<dyn DomainWrite>,
    chat: Option<Arc<ChatPage>>,
    decisions: Option<Arc<DecisionStore>>,
    front_health: Option<Arc<dyn FrontHealth>>,
    slice: Option<SliceRead>,
    seat_walk: Option<Arc<dyn crate::seat_walk::SeatWalk>>,
    tasks: Option<crate::home_work::TaskRows>,
    due_truth: Option<crate::home_work::TaskRows>,
    child_census: Option<Arc<dyn crate::seat_walk::ChildCensus>>,
    roster_sources: Option<Arc<crate::seat_walk::RosterSources>>,
    live: crate::live::LiveSources,
    board_cache: crate::live::BoardCache,
    board: Arc<crate::console_board::ConsoleBoard>,
    unread_cache: Mutex<UnreadCache>,
    voice_briefing_cache: Mutex<Option<(std::time::Instant, crate::voice_front::LiveBriefing)>>,
}

pub type SliceRead = Arc<dyn Fn(usize) -> Value + Send + Sync>;

static CHAT_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_chat.css")]));
const HOME_STYLE: &str = include_str!("../assets/console_homegrid.css");
static ON_YOU_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_on_you.css")]));
static SEATS_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[include_str!("../assets/console_seats.css")]));
const LOOK_CSS: &str = include_str!("../assets/console_look.css");
static ACTIVITY_STYLE: LazyLock<String> = LazyLock::new(|| crate::render::shipped_css(&[LOOK_CSS, include_str!("../assets/console_activity.css")]));
const HOMEGRID_CSS: &[u8] = include_bytes!("../assets/console_homegrid.css");
const HOMEGRID_JS: &[u8] = include_bytes!("../assets/console_homegrid.js");
const VOICE_CSS: &[u8] = include_bytes!("../assets/console_voice.css");
const VOICE_STT_PATH: &str = "/api/owner/voice/stt";
const VOICE_EOT_PATH: &str = "/api/owner/voice/eot";
/// The absolute ceiling on one voice/stt request body — above every catalogued
/// `console.voice_stt_max_audio_bytes` value (its own max is 16 MiB), so the catalog knob can
/// never ask the front to hold more than this. It is also the cap when no chat page is bound
/// to read the knob; bound, the knob's own (lower) value is the effective cap.
const VOICE_STT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// On Home and On you, the pages whose first line says who is signed in.
const SIGN_OUT_JS: &str = include_str!("../assets/console_sign_out.js");
static SHELL_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js")]));
static CHAT_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_chat.js")]));
static DECIDE_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), SIGN_OUT_JS, include_str!("../assets/console_decide.js")]));
static HOME_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), SIGN_OUT_JS, include_str!("../assets/console_homegrid.js")]));
static PARTS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_parts.js")]));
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
        let store = BackingStore::new(state_root.clone(), ReadLimits::from_settings(&settings));
        let cache = Arc::new(PageCache::from_settings(&settings));
        let held = Arc::downgrade(&cache);
        fleetd_infra::heap::register(move || held.upgrade().map(|cache| cache.census()));
        let fills = FillPool::new(settings.fill_workers, settings.max_memo_entries);
        let metrics = Arc::new(PageMetrics::new(settings.timings_window));
        let board = Arc::new(crate::console_board::ConsoleBoard::new(crate::console_board::ConsoleSources::live(&state_root), true));
        Ok(Self {
            windows: crate::sessions::windows::Windows::new(&state_root), window_changes: Mutex::new(()),
            state_root, settings, write_token: token, tailnet, tailnet_name: String::new(), owner_device: None, lan_bind: None, store, cache, fills, metrics,
            limiter: ConnectionLimiter::new(), authority, writer,
            chat: None, decisions: None, front_health: None, slice: None, seat_walk: None,
            tasks: None, due_truth: None, child_census: None, roster_sources: None,
            live: crate::live::LiveSources::default(), board_cache: crate::live::BoardCache::default(), board, unread_cache: Mutex::new(UnreadCache::default()), voice_briefing_cache: Mutex::new(None),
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

    /// Bind live in-memory front gauges to the Health page.
    pub fn with_front_health(mut self, health: Arc<dyn FrontHealth>) -> Self {
        self.front_health = Some(health);
        self
    }

    pub fn with_slice(mut self, slice: SliceRead) -> Self {
        self.slice = Some(slice);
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

    /// Bind duty 8's resident `follow.jsonl` fold (goals + open rows) so `/big-asks`, `/plan`, and `/work` fallback
    /// read from the one warm task fold instead of re-streaming `follow.jsonl` from disk.
    pub fn with_follow_rows(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.store = self.store.with_follow_rows(rows);
        self
    }

    /// Bind `fleetd-front`'s `NotaryDuty` seat notary reader so `/signing`, `/seats`, `/health`, and `/sensors`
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

    /// Bind the resident's live ops and settings product to the console's live pages (`work`, `whispers`, `settings`).
    pub fn with_live(mut self, live: crate::live::LiveSources) -> Self {
        self.live = live;
        self
    }

    /// Replace the console's capacity-board SWR cache (e.g. with a deterministic clock in tests).
    pub fn with_board_cache(mut self, board_cache: crate::live::BoardCache) -> Self {
        self.board_cache = board_cache;
        self
    }

    /// A page's data: live Chat, Health, Home, Work, Slice, Seats, Team, Roster, and bound resident readers, every other page from backing reads.
    fn read_data(&self, page: &Page, arg: &str, query: &Map<String, Value>) -> PageData {
        // A stale held seat read is refilled off the request on the fill pool, as the "seats" page's own stale draw
        // is (`spawn_background_fill` for page "seats", key "seats").
        let refill = |claim: u64| {
            if let Some(seats) = crate::registry::page_by_key("seats") {
                self.spawn_background_fill(seats, "seats".to_owned(), claim, String::new(), Map::new());
            } else {
                self.cache.cancel_fill("seats", claim);
            }
        };
        let old_orca_refill = |claim: u64| self.spawn_old_orca_fill(claim);
        read_page_data(
            &self.store, &self.settings,
            self.chat.as_deref(), self.decisions.as_deref(),
            self.front_health.as_deref(), &self.metrics,
            self.seat_walk.as_deref(), self.slice.as_ref(), self.tasks.as_ref(), self.due_truth.as_ref(),
            self.child_census.as_deref(), self.roster_sources.as_deref(), &self.live, &self.board,
            Some(&self.cache), Some(&refill), Some(&old_orca_refill),
            page, arg, query,
        )
    }

    fn board_on(&self) -> bool {
        self.board.enabled()
    }

    /// `fleet q goal`'s reader: the board page's own [`Self::read_data`] (the same health, seats and in-process ops),
    /// narrowed to the card crate::goal graded there, so the verb and the page cannot disagree. Null while the board's
    /// host file is absent (the page answers 404 then too).
    pub fn goal_card(&self) -> serde_json::Value {
        if !self.board_on() {
            return serde_json::Value::Null;
        }
        let data = self.read_data(&crate::console_board::PAGE, "", &Map::new());
        data.facts.get("card").cloned().unwrap_or(serde_json::Value::Null)
    }

    /// Cached 15 s operational briefing snapshot for the fast voice front (stack top lines,
    /// land-flow scoreboard, capacity board load line, open owner directives, top P0 tasks).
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
        let land_scoreboard = crate::voice_front::read_land_flow_scoreboard(None);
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
        let fresh = crate::voice_front::LiveBriefing {
            stack_top,
            land_scoreboard,
            capacity_load,
            open_directives,
            top_p0_tasks,
        };
        let mut guard = self.voice_briefing_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((std::time::Instant::now(), fresh.clone()));
        fresh
    }

    pub fn seat_check(&self, seat: &str) -> serde_json::Value {
        let Some(page) = page_by_key("seats") else {
            return serde_json::json!({"state": "unknown", "why": "the seats page is not registered"});
        };
        let data = self.read_data(page, "", &Map::new());
        crate::roster::seat_check_doc(&data, seat)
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
        (self.settings.tls && self.settings.tls_port != 0 && !self.tailnet_name.is_empty())
            .then(|| format!("https://{}:{}", self.tailnet_name, self.settings.tls_port))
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
        self.board = Arc::new(crate::console_board::ConsoleBoard::new(crate::console_board::ConsoleSources::live(&global), true));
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
                        of,
                        head_only,
                        max_events,
                    } => self.serve_sse(stream, &of, head_only, max_events, closing),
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
            && (matches!(target.path.as_str(), "/console_homegrid.css" | "/console_homegrid.js" | "/console_windows.js" | "/console_decide.js" | "/console_voice.js" | "/console_voice.css")
                || target.query.contains_key("part"));
        let matched = if remote && !ancillary && addr.port() != 0 && self.tailnet.as_ref().is_some_and(|d| d.bind_ip != peer)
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
                && (!remote || crate::registry::CONSOLE_WRITE_ROUTES.contains(&target.path.as_str()));
            let control = remote && device::control_post(&target.path)
                && (target.path == device::SIGN_OUT || self.default_inline_policy() || self.settings.write_routes.contains(&target.path));
            if (listener == ListenerKind::Loopback || remote) && (inline || control) {
                let renewal = if remote {
                    let Some(cookie) = device.as_ref().and_then(|d| self.device_write(&request, d, listener)) else {
                        drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                        return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in on an enrolled owner device and reload."})));
                    };
                    Some(cookie)
                } else {
                    if let Some(why) = self.write_refusal(&request, peer) {
                        drain_content_length(body_stream, &request, self.settings.max_request_bytes);
                        return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":why,"code":"not_the_owners_page"})));
                    }
                    None
                };
                let mut response = self.answer_write(&target.path, &request, body_stream, device.as_ref(), listener);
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
        let asset: Option<&[u8]> = match target.path.as_str() {
            "/console_homegrid.js" => Some(HOMEGRID_JS),
            "/console_windows.js" => Some(include_bytes!("../assets/console_windows.js")),
            "/console_decide.js" => Some(include_bytes!("../assets/console_decide.js")),
            "/console_voice.js" => Some(include_bytes!("../assets/console_voice.js")),
            _ => None,
        };
        if let Some(asset) = asset {
            return Dispatch::Response(HttpResponse {
                status: 200,
                content_type: "text/javascript; charset=utf-8".into(),
                body: asset.to_vec(),
                extra_headers: String::new(),
                head_only: request.method == "HEAD",
            });
        }
        if target.path.starts_with("/api") {
            return Dispatch::Response(HttpResponse::plain(404, "no such page"));
        }
        // /node-history is no PAGES row: it serves the page and document example-project's collector writes (crate::node_history).
        if let Some(resp) = crate::node_history::serve(&target.path, &self.settings, request.method == "HEAD") {
            return Dispatch::Response(resp);
        }
        if self.board_on() {
            if let Some(resp) = crate::dropped_sections::serve(&target.path, request.method == "HEAD") {
                return Dispatch::Response(resp);
            }
        }
        let first = target.path.trim_start_matches('/').split('/').next().unwrap_or("");
        let key = if first.is_empty() { "home" } else { first };
        let page = match page_by_key(key).or_else(|| crate::registry::alias_page_by_key(key)) {
            Some(page) => page,
            None if key == crate::console_board::PAGE.key && self.board_on() => &crate::console_board::PAGE,
            None if key == crate::console_board::ALIAS_PAGE.key && self.board_on() => &crate::console_board::ALIAS_PAGE,
            None if key == crate::activity_page::PAGE.key && self.board_on() => &crate::activity_page::PAGE,
            None if key == crate::due_truth::PAGE.key && self.due_truth.is_some() => &crate::due_truth::PAGE,
            None => return Dispatch::Response(HttpResponse::plain(404, "no such page")),
        };
        let arg = target
            .path
            .trim_start_matches('/')
            .split_once('/')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
        // Chat streams an opened room, never the list.
        if page.supports_stream
            && target.query.get("stream").and_then(Value::as_str) == Some("1")
            && (page.key != "chat" || !arg.is_empty())
        {
            let max_events = target
                .query
                .get("max_events")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok());
            return Dispatch::Sse {
                of: if page.key == "chat" { Streamed::Room(arg) } else { Streamed::Seat(arg) },
                head_only: request.method == "HEAD",
                max_events,
            };
        }

        let gauge = listener == ListenerKind::Loopback
            && is_loopback_peer(peer)
            && request.header(GAUGE_HEADER) == Some("1");
        let began = Instant::now();
        let read_mark = fleetd_infra::proc::thread_read_mark();
        let renewal = device.and_then(|d| self.device_cookie(request, d));
        let is_json = target.query.get("format").and_then(Value::as_str) == Some("json");
        if !is_json && matches!(page.key, "roster" | "team") {
            let mut params: Vec<String> = Vec::new();
            let has_group = target.query.get("group").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
            if page.key == "team" && !has_group {
                params.push("group=project".to_owned());
            }
            for k in ["group", "state", "project", "q", "seat", "all"] {
                if let Some(v) = target.query.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    params.push(format!("{k}={}", crate::pages_b2::qenc(v)));
                }
            }
            let loc = if params.is_empty() { "/seats".to_owned() } else { format!("/seats?{}", params.join("&")) };
            return Dispatch::Response(HttpResponse {
                status: 302,
                content_type: "text/plain; charset=utf-8".into(),
                body: format!("Redirecting to {loc}\n").into_bytes(),
                extra_headers: format!("Location: {loc}\r\n"),
                head_only: request.method == "HEAD",
            });
        }
        let limited = listener == ListenerKind::Loopback && request.header("x-fleet-window").is_some();
        let owner_ok = !limited && (renewal.is_some() || self.owner_can_act(
            listener, peer, &cookie_value(request.header("cookie"), "fleet_owner"),
        ));
        // Only HTML gets a request-specific projection. JSON, parts and held
        // data never share controls between an owner, a reader and a window.
        let window = if limited && !is_json && !target.query.contains_key("part") {
            self.active_window(request)
        } else { None };
        let window_write = window.is_some() && match page.key {
            "chat" => self.chat.is_some() && self.settings.write_routes.contains("/api/owner/chat"),
            "on-you" => self.decisions.is_some() && self.settings.write_routes.contains("/api/decisions/verdict"),
            _ => false,
        };
        let read_only = !owner_ok && !window_write;

        // Handle `?part=<name>` (e.g. `/signing?part=receipts`), always fresh & uncached.
        if let Some(part) = target.query.get("part").and_then(Value::as_str) {
            if page.parts.contains(&part) {
                let mut data = self.read_part(page, part);
                if read_only {
                    make_read_only(&mut data);
                }
                let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
                let read_key = format!("{}.{part}", page.key);
                self.metrics.note_page_wall(&read_key, spent_ms, Some(0.0), gauge);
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
                let html = render_part_html(page, part, &data, &self.settings);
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
        let cache_key = page_cache_key(page, &arg, &target.query);
        let signing_fresh = page.key == "signing"
            && (target.query.contains_key("entry") || target.query.contains_key("land"));
        let held = ttl_s > 0.0 && !(is_json && page.key == "chat") && !signing_fresh;
        let built_at = UtcTimestamp::now();
        let (mut data, mut gen, read_at, from_hold) = if held {
            // A new install's first visit (`skip_empty = !gauge`): a held read that found nothing is re-read on
            // visit, and concurrent cold misses coalesce atomically across read_data -> PageCache::put.
            let moved = |facts: &Map<String, Value>| page.key == "chat" && self.chat.as_ref().is_some_and(|c| c.moved(facts, &arg));
            let looked = match self.cache.lookup_cold(&cache_key, ttl_s, !gauge, !is_json) {
                ColdLookup::Fresh(cached, _) if moved(&cached.facts) => ColdLookup::Miss,
                ColdLookup::Stale { data: cached, claim, .. } if moved(&cached.facts) => {
                    if let Some(claim) = claim { self.cache.cancel_fill(&cache_key, claim); }
                    ColdLookup::Miss
                }
                kept => kept,
            };
            match looked {
                ColdLookup::Fresh(cached, gen) => {
                    let at = self.cache.read_at(&cache_key);
                    (cached, gen, at, true)
                }
                ColdLookup::Stale { data: cached, generation, claim } => {
                    let at = self.cache.read_at(&cache_key);
                    if let Some(claim) = claim {
                        self.spawn_background_fill(page, cache_key, claim, arg.clone(), target.query.clone());
                    }
                    (cached, generation, at, true)
                }
                ColdLookup::Lead(guard) => {
                    let fresh = self.read_data(page, &arg, &target.query);
                    let gen = guard.commit(fresh.clone());
                    (fresh, gen, built_at, false)
                }
                ColdLookup::Miss => {
                    let fresh = self.read_data(page, &arg, &target.query);
                    let gen = if !is_json { self.cache.put(cache_key, fresh.clone()) } else { 0 };
                    (fresh, gen, built_at, false)
                }
            }
        } else {
            (self.read_data(page, &arg, &target.query), 0, None, false)
        };
        // Keep the expensive backing reads under the page TTL, never the board or its age.
        // As on Home, enrich each draw after the hold and do not reuse a previous JSON encoding.
        if self.live.op.is_some() && matches!(page.key, "quota" | "pulse" | "plan") {
            let enrich = match page.key {
                "quota" => crate::live::quota,
                "pulse" => crate::live::pulse,
                _ => crate::live::plan,
            };
            let board_ttl = self.settings.effective_ttl_s("seats", gauge);
            data = enrich(data, &self.live, &self.board_cache, board_ttl);
            gen = 0;
        }
        if from_hold && page.key == "home" {
            // A held Home still reads its fresh tiles on this draw (home_work::fresh_tiles), so no encoding of it is reused.
            data = crate::home_work::refresh_held_home(data, &self.store, &self.settings, self.chat.as_deref(), self.decisions.as_deref());
            gen = 0;
        }

        if read_only {
            make_read_only(&mut data);
        } else if let (Some(chat), "chat") = (&self.chat, page.key) {
            if data.facts.get("room").is_some_and(Value::is_object) {
                chat.controls(&mut data.facts, &self.settings);
                if window_write { data.facts.insert("window".into(), Value::Bool(true)); }
                if !self.settings.write_routes.contains("/api/owner/react") { data.facts.remove("reacts"); }
            }
        } else if window_write && page.key == "on-you" {
            data.facts.insert("answers".into(), serde_json::json!(["verdict"]));
            data.facts.insert("window".into(), Value::Bool(true));
        }
        let status = data.facts.remove("status").and_then(|s| s.as_u64()).map_or(200, |s| s as u16);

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
                .note_page_wall(page.key, spent_ms, Some(0.0), gauge);
            self.metrics
                .note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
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
            ListenerKind::Loopback if owner_ok => self.authority.door_url(),
            ListenerKind::Tailnet | ListenerKind::TailnetTls
                if owner_ok && matches!(page.key, "settings" | "seats" | "team" | "quota" | "roster" | "capacity")
                && self.default_inline_policy() => Some(device::CONTROLS.to_owned()),
            _ => None,
        };
        let mut main = if chat_page {
            let mut facts = data.facts.clone();
            if !read_only && !facts.get("room").is_some_and(Value::is_object) {
                if let Some(chat) = &self.chat { chat.controls(&mut facts, &self.settings); }
            }
            Some(crate::chat::draw(&Value::Object(facts)))
        } else if on_you_page {
            Some(crate::decisions::draw_on_you_with(&data, &self.settings))
        } else if page.key == "health" {
            Some(crate::health::draw(&data))
        } else if crate::activity_page::is_board(page.key) {
            Some(crate::activity_page::draw(&data, page.path, &target.query))
        } else if page.key == "seats" {
            let can_dm = !read_only && self.settings.write_routes.contains("/api/owner/dm");
            let zone = crate::render::display_zone(&self.settings);
            Some(crate::pages_people_trace::draw_seats_page(&data, door.as_deref(), can_dm, &target.query, &zone))
        } else if page.key == crate::due_truth::PAGE.key {
            Some(crate::due_truth::draw(&data))
        } else if page.key == "home" {
            Some(crate::home_work::draw_home(&data, door.as_deref()))
        } else if page.key == "map" {
            Some(crate::map_page::draw(&data, &target.query))
        } else if page.key == "sessions" {
            Some(crate::pages_tail::draw_sessions_page(&data, door.as_deref(), &target.query, self.settings.tray_max))
        } else {
            crate::pages_b1::draw(page, &data, &target.query, page_write, door.as_deref())
                .or_else(|| crate::render::draw_view(page.key, &data, door.as_deref(), &target.query))
        };
        if let Some(body) = &mut main {
            if owner_ok && matches!(page.key, "home" | "on-you") {
                let controls = if device.is_some() { Some(device::CONTROLS.to_owned()) } else { self.authority.door_url() };
                body.insert_str(0, &signed_in_line(device.map(|d| d.name.as_str()), controls.as_deref()));
            } else if matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
                && read_only
                && self.owner_device.is_some()
            {
                let entry = match (device, missing_worker, unidentified) {
                    (Some(_), _, _) => Entry::Device,
                    (None, Some(worker), _) => Entry::Unproven(worker),
                    (None, None, Some(why)) => Entry::Unidentified(why),
                    (None, None, None) => Entry::Viewer,
                };
                let at = if crate::activity_page::is_board(page.key) { body.len() } else { 0 };
                body.insert_str(at, &sign_in_card(entry));
            }
        }
        if crate::activity_page::is_board(page.key) {
            if let Some(body) = &mut main {
                let neutral = crate::console_board::neutral_page(body.as_str());
                *body = neutral;
            }
        }
        let script = if chat_page { CHAT_SCRIPT.as_str() }
            else if on_you_page && !read_only && token.is_some() { DECIDE_SCRIPT.as_str() }
            else if page.key == "actuators" && can_act { ACTUATORS_SCRIPT.as_str() }
            else if page.key == "experts" && can_exp { EXPERTS_SCRIPT.as_str() }
            else if page.key == "models" && can_mod { MODELS_SCRIPT.as_str() }
            else if page.key == "home" { HOME_SCRIPT.as_str() }
            else if !page.parts.is_empty() { PARTS_SCRIPT.as_str() }
            else { SHELL_SCRIPT.as_str() };
        let style = if chat_page { CHAT_STYLE.as_str() } else if page.key == "home" { HOME_STYLE } else if on_you_page { ON_YOU_STYLE.as_str() } else if page.key == "seats" { SEATS_STYLE.as_str() } else if crate::activity_page::is_board(page.key) { ACTIVITY_STYLE.as_str() } else { "" };
        let unread = self.chat.as_deref().map(|c| c.unread_summary(&self.settings, &self.unread_cache));
        let chat_badge = unread.as_ref().and_then(UnreadSummary::badge);
        let total = unread.as_ref().map(UnreadSummary::total);
        let mentions = unread.as_ref().map_or(0, |u| u.mentions);
        let beacon = (unread.as_ref().map_or(0, |u| u.unread as u64), mentions as u64);
        let badge_pair = chat_badge.as_deref().map(|b| [("chat", b)]);
        let render_opts = RenderOptions {
            write_token: if matches!(page.key, "actuators" | "experts" | "models") && !page_write { None } else { token },
            advanced: effective_adv, read_only, main: main.as_deref(), style, script,
            reading_only_notice: listener == ListenerKind::Loopback && !owner_ok && window.is_none(), beacon,
            extras: if self.board_on() { &[&crate::activity_page::PAGE][..] } else { &[] },
        };
        let hub_https = self.hub_https_base();
        let meta = ShellMeta {
            // The direct TCP listener serves HTTP; never infer transport from a Host or forwarding header.
            tailnet_http: listener == ListenerKind::Tailnet,
            hub_https: hub_https.as_deref(),
            stamp: Some(Stamp::from_page_data(&data, read_at, built_at)),
            beacon: total.as_deref(), mentions,
            badges: badge_pair.as_ref().map_or(&[], |pair| pair.as_slice()),
            window_ttl: self.windows_enabled().then_some(self.settings.window_ttl_s),
            approved_window: window.as_ref().map(|a| (a.device.as_str(), a.until)),
        };
        let html = render_html_with_meta(page, &data, &self.settings, render_opts, meta);
        let weight = page_weight(&html);
        self.metrics.record_overweight(page.key, over_budget(&self.settings.budgets, page.key, &weight));
        self.metrics.note_page_wall(page.key, began.elapsed().as_secs_f64() * 1000.0, Some(0.0), gauge);
        self.metrics
            .note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
        Dispatch::Response(HttpResponse {
            status, content_type: "text/html; charset=utf-8".into(),
            body: html.into_bytes(), extra_headers, head_only: request.method == "HEAD",
        })
    }

    fn spawn_background_fill(&self, page: &'static Page, cache_key: String, claim: u64, arg: String, query: Map<String, Value>) {
        let (store, settings) = (self.store.clone(), self.settings.clone());
        let (chat, decisions, front_health) = (self.chat.clone(), self.decisions.clone(), self.front_health.clone());
        let (metrics, seat_walk, slice, tasks, due_truth) = (Arc::clone(&self.metrics), self.seat_walk.clone(), self.slice.clone(), self.tasks.clone(), self.due_truth.clone());
        let (child_census, roster_sources, live, board) = (self.child_census.clone(), self.roster_sources.clone(), self.live.clone(), Arc::clone(&self.board));
        let (cache, cancel_key) = (Arc::clone(&self.cache), cache_key.clone());
        let submitted = self.fills.submit(Box::new(move || {
            let mut guard = FillClaimGuard { cache: Arc::clone(&cache), key: cache_key.clone(), claim, armed: true };
            let read_mark = fleetd_infra::proc::thread_read_mark();
            let fresh = read_page_data(
                &store, &settings, chat.as_deref(), decisions.as_deref(),
                front_health.as_deref(), &metrics, seat_walk.as_deref(), slice.as_ref(), tasks.as_ref(), due_truth.as_ref(),
                child_census.as_deref(), roster_sources.as_deref(), &live, &board,
                Some(&cache), None, None,
                page, &arg, &query,
            );
            metrics.note_page_read(page.key, fleetd_infra::proc::thread_read_delta(read_mark));
            cache.finish_fill(cache_key, claim, fresh);
            guard.armed = false;
        }));
        if !submitted { self.cache.cancel_fill(&cancel_key, claim); }
    }

    fn spawn_old_orca_fill(&self, claim: u64) {
        let Some(walk) = self.seat_walk.clone() else {
            self.cache.cancel_fill(OLD_ORCA_CACHE_KEY, claim);
            return;
        };
        let (store, cache) = (self.store.clone(), Arc::clone(&self.cache));
        let metrics = Arc::clone(&self.metrics);
        let submitted = self.fills.submit(Box::new(move || {
            let mut guard = FillClaimGuard {
                cache: Arc::clone(&cache),
                key: OLD_ORCA_CACHE_KEY.to_owned(),
                claim,
                armed: true,
            };
            let read_mark = fleetd_infra::proc::thread_read_mark();
            let fresh = pack_old_orca_report(store.read_old_orca_daemons(walk.as_ref()));
            metrics.note_page_read(OLD_ORCA_CACHE_KEY, fleetd_infra::proc::thread_read_delta(read_mark));
            cache.finish_fill(OLD_ORCA_CACHE_KEY.to_owned(), claim, fresh);
            guard.armed = false;
        }));
        if !submitted {
            self.cache.cancel_fill(OLD_ORCA_CACHE_KEY, claim);
        }
    }

    fn read_part(&self, page: &Page, part: &str) -> PageData {
        if page.key == "signing" && part == "receipts" {
            return self.store.read_signing_receipts();
        }
        self.store.read_page(page, "", &Map::new())
    }

    fn serve_sse<S: Read + Write>(
        &self,
        stream: &mut S,
        of: &Streamed,
        head_only: bool,
        max_events: Option<usize>,
        closing: &AtomicBool,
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
        let (generation, gone): (Box<dyn Fn() -> Option<u64> + '_>, &[u8]) = match of {
            Streamed::Seat(seat) => (Box::new(move || self.store.sensors_generation(seat)), b"event: gone\ndata: no such seat\n\n"),
            Streamed::Room(room) => (Box::new(move || self.chat.as_ref()?.generation(room)), b"event: gone\ndata: no such room\n\n"),
        };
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
        while Instant::now() < deadline && !closing.load(Ordering::SeqCst) {
            thread::sleep(poll);
            // A reader who left is only noticed by a write, so a quiet stream says nothing now and then instead of
            // holding its place until the deadline.
            if beat.elapsed() >= STREAM_BEAT {
                beat = Instant::now();
                if stream.write_all(b":\n\n").and_then(|()| stream.flush()).is_err() { break; }
            }
            match generation() {
                None => {
                    let _ = stream.write_all(gone);
                    let _ = stream.flush();
                    break;
                }
                Some(next_gen) if next_gen != gen => {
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
        Ok(())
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

    /// The audio body for [`VOICE_STT_PATH`]: Content-Length bytes up to the effective cap —
    /// the catalogued `console.voice_stt_max_audio_bytes`, never above [`VOICE_STT_MAX_BODY_BYTES`]
    /// — enforced on the declared length before a byte is buffered, so an oversize segment is
    /// refused (413) without the front holding it, the same refusal `voice_stt` would answer
    /// after the read. Read exactly like `write_payload` reads a JSON body — a declared
    /// oversize or a short read is the same 413, never a partial segment forwarded upstream.
    fn answer_voice_stt<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let cap = self
            .chat
            .as_ref()
            .map(|chat| chat.voice_stt_max_audio_bytes())
            .unwrap_or(VOICE_STT_MAX_BODY_BYTES)
            .min(VOICE_STT_MAX_BODY_BYTES);
        let too_large = || {
            HttpResponse::json(
                413,
                serde_json::json!({"error": "the audio body is required, and at most console.voice_stt_max_audio_bytes (16 MiB at most)"}),
            )
        };
        let Some(size) = request
            .header("content-length")
            .and_then(|x| x.parse::<usize>().ok())
            .filter(|size| *size <= cap)
        else {
            return too_large();
        };
        if size == 0 {
            return HttpResponse::json(400, serde_json::json!({"error": "an audio body is required"}));
        }
        let mut audio = vec![0u8; size];
        if stream.read_exact(&mut audio).is_err() {
            return too_large();
        }
        let content_type = request.header("content-type").unwrap_or("").to_owned();
        let turn = voice_turn_meta(request);
        match self.chat.as_ref().map(|chat| chat.voice_stt(&audio, &content_type, turn.as_ref())) {
            Some((status, body)) => HttpResponse::json(status, body),
            None => HttpResponse::json(
                503,
                serde_json::json!({"error": "the chat page is not mounted; voice/stt has no upstream"}),
            ),
        }
    }

    fn answer_voice_eot<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let cap = crate::chat::VOICE_EOT_MAX_BODY_BYTES;
        let too_large = || {
            HttpResponse::json(
                413,
                serde_json::json!({"error": "the audio body is required, and at most 524288 bytes (512 KiB)"}),
            )
        };
        let Some(size) = request
            .header("content-length")
            .and_then(|x| x.parse::<usize>().ok())
            .filter(|size| *size <= cap)
        else {
            return too_large();
        };
        if size == 0 {
            return HttpResponse::json(400, serde_json::json!({"error": "an audio body is required"}));
        }
        let mut audio = vec![0u8; size];
        if stream.read_exact(&mut audio).is_err() {
            return too_large();
        }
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
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
    ) -> HttpResponse {
        let response = if path == VOICE_STT_PATH {
            self.answer_voice_stt(request, body_stream)
        } else if path == VOICE_EOT_PATH {
            self.answer_voice_eot(request, body_stream)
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
        } else if device.is_some() && device::control_post(path) {
            match crate::door::validate_post_shape(path, fields) {
                Err(why) => HttpResponse::json(400, serde_json::json!({"error":why,"code":"invalid_shape"})),
                Ok(()) => self.dispatch_write(path, payload),
            }
        } else if path == "/api/owner/voice/tts" {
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
        } else {
            self.dispatch_write(path, payload)
        }
        };
        let label = device.map_or("hub:loopback", |d| d.binding.as_str());
        self.with_write_receipt(path, response, label)
    }

    fn with_write_receipt(&self, path: &str, response: HttpResponse, label: &str) -> HttpResponse {
        if self.authority.signs_in_owner() && self.authority.record_console_write(path, response.status, label).is_err() {
            return HttpResponse::json(503, serde_json::json!({"code":"unknown", "error":"Outcome UNKNOWN: receipt unavailable. Check the result before retrying."}));
        }
        response
    }

    fn dispatch_write(&self, path: &str, payload: Value) -> HttpResponse {
        // RAII Drop guard guarantees cache invalidation even if writer errors or panics.
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
        if let (Some(chat), Some(fields)) = (&self.chat, payload.as_object()) {
            let answered = match path {
                "/api/owner/chat" => Some(chat.post(fields)),
                "/api/owner/chat/open" => Some(chat.open(fields)),
                "/api/owner/chat/read" => Some(chat.mark_read(fields)),
                "/api/owner/meld/open" => Some(chat.open_meld(fields)),
                "/api/owner/reply" => Some(chat.reply(fields)),
                "/api/owner/react" => Some(chat.react(fields)),
                "/api/owner/dm" => Some(chat.dm(fields)),
                _ => None,
            };
            if let Some((status, body)) = answered {
                return HttpResponse::json(status, body);
            }
        }
        if let (Some(decisions), Some(fields)) = (&self.decisions, payload.as_object()) {
            if let Some((status, body)) = decisions.handle_post(path, fields) {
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
            && !voice_audio_request(request)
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
                    && (host_allowed(host, &door.bind_host, port)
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

    /// Pre-warm the shared seat-records cache off-request when `console.warm_on_start` is enabled
    /// and a seat walk is bound, so the first `/team` or `/seats` request answers warm.
    pub fn warm_on_start(&self) {
        if !self.settings.warm_on_start || self.seat_walk.is_none() || self.settings.seats_ttl_s <= 0.0 {
            return;
        }
        if self.cache.get("seats", self.settings.seats_ttl_s).is_some() {
            return;
        }
        let (store, settings, seat_walk, cache) = (self.store.clone(), self.settings.clone(), self.seat_walk.clone(), Arc::clone(&self.cache));
        let (child_census, roster_sources) = (self.child_census.clone(), self.roster_sources.clone());
        let _ = self.fills.submit(Box::new(move || {
            let _ = held_seats(Some(&cache), &settings, &store, seat_walk.as_deref(), child_census.as_deref(), roster_sources.as_deref(), None);
        }));
    }
}

enum Dispatch {
    Response(HttpResponse),
    Sse {
        of: Streamed,
        head_only: bool,
        max_events: Option<usize>,
    },
}

/// How often a quiet stream checks that its reader is still there.
const STREAM_BEAT: Duration = Duration::from_secs(5);

/// What an open page waits on: a seat's sensor feeds, or a chat room's log.
enum Streamed { Seat(String), Room(String) }

fn page_cache_key(page: &Page, arg: &str, query: &Map<String, Value>) -> String {
    if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) {
        return "seats".to_owned();
    }
    if crate::activity_page::is_board(page.key) {
        return crate::console_board::PAGE.key.to_owned();
    }
    if page.key == "sensors" && arg.is_empty() {
        if let Some(seat) = query.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return format!("sensors:{seat}");
        }
    }
    if page.key == "chat" {
        let mut parts = vec![arg.to_owned()];
        for name in ["dms", "q", "unread", "all", "last", "full", "tome"] {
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
    if let (true, Some(seat)) = (
        page.key == "loop",
        query.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
    ) {
        return format!("loop:seat={seat}");
    }
    if page.key == "whispers" {
        let mut parts = Vec::new();
        for name in ["hours", "seat"] {
            if let Some(v) = query.get(name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(format!("{name}={v}"));
            }
        }
        return if parts.is_empty() {
            "whispers".to_owned()
        } else {
            format!("whispers:{}", parts.join("&"))
        };
    }
    if page.key == "trace" {
        let mut parts = Vec::new();
        if let Some(since) = query
            .get("since")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "1h")
        {
            parts.push(format!("since={since}"));
        }
        for name in ["until", "seat"] {
            if let Some(v) = query.get(name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(format!("{name}={v}"));
            }
        }
        return if parts.is_empty() {
            "trace".to_owned()
        } else {
            format!("trace:{}", parts.join("&"))
        };
    }
    if arg.is_empty() {
        page.key.to_owned()
    } else {
        format!("{}:{arg}", page.key)
    }
}

fn voice_turn_meta(request: &HttpRequest) -> Option<VoiceTurnMeta> {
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
    Some(VoiceTurnMeta {
        preroll_ms: num("x-fleet-voice-preroll-ms"),
        speech_ms: num("x-fleet-voice-speech-ms"),
        silence_ms: num("x-fleet-voice-silence-ms"),
        end_reason: text("x-fleet-voice-end-reason", 32),
        page: text("x-fleet-page", 128),
    })
}

fn voice_audio_request(request: &HttpRequest) -> bool {
    parse_target(&request.target).is_some_and(|t| t.path == VOICE_STT_PATH || t.path == VOICE_EOT_PATH)
        && request
            .header("content-type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("audio/"))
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
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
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
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{}{}Connection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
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
    cache: Option<&Arc<PageCache>>, settings: &ConsoleSettings,
    store: &BackingStore, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    refill: Option<&SeatsRefill<'_>>,
) -> PageData {
    let mut writer = true;
    let mut cold_guard = None;
    if let Some(c) = cache {
        match c.lookup_cold("seats", settings.seats_ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return held,
            ColdLookup::Stale { data, claim, .. } => match (claim, refill) {
                (Some(claim), Some(spawn)) => {
                    spawn(claim);
                    return data;
                }
                (Some(claim), None) => c.cancel_fill("seats", claim),
                // No claim taken and no spawner: this caller is the in-flight refill itself (its `finish_fill`
                // commits what it returns; putting here would drop the claim and the fresh read with it).
                (None, None) => writer = false,
                (None, Some(_)) => return data,
            },
            ColdLookup::Lead(guard) => cold_guard = Some(guard),
            ColdLookup::Miss => {}
        }
    }
    let fresh = read_seats_unified(store, seat_walk, child_census, roster_sources);
    if let Some(guard) = cold_guard {
        guard.commit(fresh.clone());
    } else if let Some(c) = cache {
        if writer {
            c.put("seats".into(), fresh.clone());
        }
    }
    fresh
}

const OLD_ORCA_CACHE_KEY: &str = "health:old_orca_daemons";

fn pack_old_orca_report(report: Option<Value>) -> PageData {
    let mut facts = Map::new();
    if let Some(r) = report {
        facts.insert("report".into(), r);
    }
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

/// Stale-while-revalidate cache for `store.read_old_orca_daemons(walk)` keyed under `console.seats_ttl_s`.
/// Avoids reading all seat JSON files + walking `/proc` (~6,800 read syscalls) on every uncached `/health` draw.
fn held_old_orca_daemons(
    cache: Option<&Arc<PageCache>>,
    settings: &ConsoleSettings,
    store: &BackingStore,
    walk: &dyn crate::seat_walk::SeatWalk,
    refill: Option<&SeatsRefill<'_>>,
) -> Option<Value> {
    let mut writer = true;
    let mut cold_guard = None;
    let ttl_cache = cache.filter(|_| settings.seats_ttl_s > 0.0);
    if let Some(c) = ttl_cache {
        match c.lookup_cold(OLD_ORCA_CACHE_KEY, settings.seats_ttl_s, false, true) {
            ColdLookup::Fresh(held, _) => return held.facts.get("report").cloned(),
            ColdLookup::Stale { data, claim, .. } => match (claim, refill) {
                (Some(claim), Some(spawn)) => {
                    spawn(claim);
                    return data.facts.get("report").cloned();
                }
                (Some(claim), None) => c.cancel_fill(OLD_ORCA_CACHE_KEY, claim),
                (None, None) => writer = false,
                (None, Some(_)) => return data.facts.get("report").cloned(),
            },
            ColdLookup::Lead(guard) => cold_guard = Some(guard),
            ColdLookup::Miss => {}
        }
    }
    let fresh = store.read_old_orca_daemons(walk);
    if let Some(guard) = cold_guard {
        guard.commit(pack_old_orca_report(fresh.clone()));
    } else if let Some(c) = ttl_cache.filter(|_| writer) {
        c.put(OLD_ORCA_CACHE_KEY.into(), pack_old_orca_report(fresh.clone()));
    }
    fresh
}

/// Project `seats.facts["records"]` down to the fields [`crate::pages_people_trace::draw_health_ops`]
/// and `/health?format=json` consumers read (`seat`, `state`, `status`, `reason`, `notary`, `claims`).
/// Keeps `/health` HTML identical and preserves each seat's live state reason while dropping ~750 KB
/// of per-seat `traits`/`dots`/`launch_env`/`processes`/`mood` from `/health?format=json`.
fn project_health_ops_records(records: &Value) -> Value {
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

#[allow(clippy::too_many_arguments)]
fn read_page_data(
    store: &BackingStore, settings: &ConsoleSettings,
    chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, front_health: Option<&dyn FrontHealth>,
    metrics: &PageMetrics, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    slice: Option<&SliceRead>, tasks: Option<&crate::home_work::TaskRows>,
    due_truth: Option<&crate::home_work::TaskRows>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    live: &crate::live::LiveSources, board: &crate::console_board::ConsoleBoard,
    cache: Option<&Arc<PageCache>>, refill: Option<&SeatsRefill<'_>>, old_orca_refill: Option<&SeatsRefill<'_>>,
    page: &Page, arg: &str, query: &Map<String, Value>,
) -> PageData {
    match page.key {
        k if crate::activity_page::is_board(k) => {
            let seats = held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill);
            let board_data = board.read_with_seats(&crate::health::read(front_health, metrics, settings), live.op.as_ref(), Some(&seats));
            crate::activity_page::enrich(&board_data, chat)
        }
        "home" => crate::home_work::read_home(
            store, settings, chat, decisions, seat_walk, child_census, roster_sources, tasks, live, cache, refill,
        ),
        "work" => crate::live::read("work", live, settings, query)
            .unwrap_or_else(|| crate::home_work::read_work(tasks, settings)),
        "due-truth" => crate::due_truth::read(due_truth, settings),
        "projects" => crate::projects::read(store, settings, tasks, live, page, arg, query),
        "signing" => crate::live::signing(store.read_signing_with_query(query), live),
        "chat" => match chat {
            Some(chat) => {
                let (status, data) = chat.read(arg, query, settings);
                let mut facts = data.as_object().cloned().unwrap_or_default();
                facts.insert("status".into(), Value::from(status));
                PageData { state: "ok".into(), sources: Vec::new(), facts }
            }
            None => store.read_page(page, arg, query),
        },
        "on-you" => match decisions {
            Some(d) => d.read_on_you(settings),
            None => store.read_page(page, arg, query),
        },
        "health" => {
            let mut page = crate::health::read(front_health, metrics, settings);
            if let Some(walk) = seat_walk {
                if let Some(report) = held_old_orca_daemons(cache, settings, store, walk, old_orca_refill) {
                    crate::health::attach_old_orca_daemons(&mut page, report);
                }
            }
            if seat_walk.is_some() || store.root().join("seats").is_dir() {
                // Gate 2 read rate: a /health draw is not page-cached (page_ttl_s("health") == 0), so on every draw this read the
                // seats fresh — the child census and the seat transcripts behind it cost 33-40 MB per draw (151 warm health draws
                // in the console's own window). The /seats page already holds this exact read under the "seats" key for
                // console.seats_ttl_s.
                let seats = held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill);
                if seats.state == "ok" {
                    let mut ops = Map::new();
                    for k in ["readiness", "orca", "notary", "claims", "claims_why", "panes", "pane_error"] {
                        if let Some(v) = seats.facts.get(k) {
                            ops.insert(k.into(), v.clone());
                        }
                    }
                    if let Some(records) = seats.facts.get("records") {
                        ops.insert("records".into(), project_health_ops_records(records));
                    }
                    if !ops.is_empty() {
                        page.facts.insert("ops".into(), Value::Object(ops));
                    }
                }
            }
            page
        }
        "slice" => match slice {
            Some(read) => crate::backing::slice_page(read(settings.slice_turns_shown)),
            None => store.read_page(page, arg, query),
        },
        "roster" | "seats" | "team" => read_seats_unified(store, seat_walk, child_census, roster_sources),
        _ if matches!(page.source, crate::registry::SourceKind::SeatRecords | crate::registry::SourceKind::RosterRecords) => {
            read_seats_unified(store, seat_walk, child_census, roster_sources)
        }
        "whispers" => crate::live::read("whispers", live, settings, query)
            .filter(|d| {
                d.state == "ok"
                    || !d.sources
                        .first()
                        .and_then(|s| s.why.as_deref())
                        .unwrap_or_default()
                        .contains("is not served by a built ")
            })
            .unwrap_or_else(|| store.read_page(page, arg, query)),
        "settings" => {
            let mut data = crate::live::read("settings", live, settings, query).unwrap_or_else(|| store.read_page(page, arg, query));
            if query.get("product").and_then(Value::as_str) != Some("fab") {
                let boot = crate::estate_readers::read_boot_return(store);
                for (k, v) in boot.facts { data.facts.insert(k, v); }
            }
            data
        }
        key => crate::live::read(key, live, settings, query).unwrap_or_else(|| store.read_page(page, arg, query)),
    }
}

fn read_seats_unified(
    store: &BackingStore,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>,
    roster_sources: Option<&crate::seat_walk::RosterSources>,
) -> PageData {
    let (mut data, census) = store.read_seats_with_walk(seat_walk);
    if let Some(rs) = roster_sources {
        crate::roster::enrich_roster(&mut data, store.root(), rs, census.as_ref(), child_census);
    } else {
        crate::roster::enrich_team(&mut data, census.as_ref(), child_census, None, None);
    }
    let store_global = store.global_dir();
    crate::roster::enrich_mood(&mut data, store.root(), &store_global);
    let readiness_global = roster_sources
        .map(|r| r.global_dir.as_path())
        .or_else(|| seat_walk.and_then(|w| w.global_dir()))
        .unwrap_or(store_global.as_path());
    crate::seats_readiness::enrich_readiness(
        &mut data,
        readiness_global,
        roster_sources.map(|r| &*r.settings as &dyn fleetd_seats::host::Settings),
    );
    if !data.facts.contains_key("notary") {
        if let Some(seats_doc) = store.read_signing_seats_if_bound() {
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
    data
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
}
