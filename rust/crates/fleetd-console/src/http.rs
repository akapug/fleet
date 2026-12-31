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
use post::{CHAT_IMAGE_PATH, VOICE_CALL_PATH, VOICE_EOT_PATH, VOICE_STT_PATH, VOICE_TTS_PATH, VOICE_WARM_PATH};
use crate::registry::{post, page_by_key, Page, ACTUATOR_ROUTES, EXPERT_ROUTES, MODEL_ROUTES};
use crate::render::{
    make_read_only, render_html_with_meta, sign_in_card, away_line, unmapped_note, Entry, render_json_envelope, render_part_html,
    RenderOptions, ShellMeta, Stamp,
};
use crate::sessions::windows::WindowKind;
use crate::settings::ConsoleSettings;
use fleetd_chat::fleets::local_owner;
use fleetd_chat::post::Sender;
use fleetd_chat::store::PostGate;
use fleetd_chat::viewer::{Eyes, Viewer};
use fleetd_infra::ownerwords::SentFrom;
use fleetd_infra::time::UtcTimestamp;
use fleetd_room::people::{may, Of, Person, Right, To};
use serde_json::{Map, Value};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};

pub(crate) mod assets;
mod fills;
mod wire;
use assets::*;
pub(crate) use assets::{asset as served_asset, sheet, ASSETS_AT};
pub use assets::VOICE_JS;
use fills::{held_health_readings, held_old_orca_daemons, held_seats_tracking, submit_embed_fill, submit_seats_fill, EmbedRefill};
pub(crate) use fills::{held_seats, SeatsRefill};
use wire::{drain_bounded, drain_content_length, stays_open, write_http_head, KEPT_S};
pub(crate) use wire::{is_doubled_header, parse_http_request, parse_request, parse_target, read_http_head, url_decode, HeadRead, HttpResponse, Target};
pub use wire::HttpRequest;
mod agent_page;
pub use agent_page::AgentPlace;
pub(crate) use agent_page::AgentPages;
mod calls;
pub use calls::CallLine;
mod device;
mod enrolment;
mod link;
mod linked_door;
mod orca;
mod picture;
mod shared;
mod visitor;
mod window;
pub(crate) use device::enrolled;
pub(crate) use link::{binding as person_binding, cookie as person_cookie};
pub use device::{unidentified, DeviceMatch, OwnerDevice};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub const WALK_HEADER: &str = "x-fleet-walk";
pub const GAUGE_HEADER: &str = "x-fleet-gauge";

/// Whoever keeps this sign-in did not say whether it stands. It is then no sign-in, for reading too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unanswered;

/// Whether somebody is signed in who has this right on this computer; `None` asks only that somebody is signed in.
pub(crate) fn holds(who: Option<&Person>, right: Option<To>) -> bool {
    who.is_some_and(|who| right.is_none_or(|to| may(who, Right { to, of: Of::Computer })))
}

pub trait OwnerAuthority: Send + Sync {
    /// Who holds the session in the `fleet_owner` cookie, asked for a thing `of` this computer or a project. Every page and
    /// write asks this or [`Self::signed_in_on`]; the yes or no below is only this computer's own list of sessions.
    fn signed_in(&self, token: &str, of: Of<'_>) -> Result<Option<Person>, Unanswered> {
        if self.valid_owner_session(token) { return Ok(Some(local_owner())); }
        self.linked().map_or(Ok(None), |linked| linked.person(token, of))
    }
    /// The same for a session bound to one device.
    fn signed_in_on(&self, token: &str, binding: &str, of: Of<'_>) -> Result<Option<Person>, Unanswered> {
        if self.valid_device_cookie(token, binding) { return Ok(Some(local_owner())); }
        self.linked().map_or(Ok(None), |linked| linked.person(token, of))
    }
    /// The people of linked projects who may sign in here (crate::linked); none where this door keeps no such list.
    fn linked(&self) -> Option<&crate::linked::Linked> { None }
    /// Whether this cookie is a live session of the owner's, made on whichever device.
    fn owner_session(&self, token: &str) -> bool { self.valid_owner_session(token) }
    /// Whether the `fleet_owner` cookie's token is a live session of this computer's own list. There is no
    /// implicit or default identity; an absent or invalid token is always `false`.
    fn valid_owner_session(&self, token: &str) -> bool;
    fn device_read(&self, _path: &str, _param: &str) -> Result<Value, (u16, String)> {
        Err((404, "no such page".into()))
    }
    /// A code that lets `person`, an id of the list of people, in once (http/link.rs).
    fn link_for(&self, _person: &str) -> Option<String> { None }
    /// The session of `person`'s browser for his code, which is spent by it.
    fn come_in(&self, _code: &str, _person: &str) -> Option<String> { None }
    /// Whether `token` is a session of `person`'s browser. It says who he is and gives him nothing: that is his line's to say.
    fn is_person(&self, _token: &str, _person: &str) -> bool { false }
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
    tailnet_name: std::sync::OnceLock<String>,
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
    /// The shared rooms behind `/v1/` (http/shared.rs); none while `chat.shared_rooms` is empty.
    shared: Option<Arc<fleetd_chat::fleets::Shared>>,
    lines: shared::Lines,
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
    card_bookings: crate::estate_readers::CardBookings,
    /// Cache generation of `"seats"` last returned by [`Self::seat_dots`]: lets the watcher reuse a
    /// newer warm/SWR fill (including [`Self::warm_on_start`]) while forcing a fresh read on an
    /// immediate post-remedy re-check of the same generation.
    last_dots_gen: AtomicU64,
    /// Test-only override for `settings.page_window_s` (`f64::NAN` bits when unset).
    page_window_s_override: AtomicU64,
}

/// A socket's device as the tailnet daemon knows it: (stable node ID, operating system).
pub type DeviceOs = Arc<dyn Fn(SocketAddr) -> Option<(String, String)> + Send + Sync>;

/// How long the sound of a voice request may stand still on its way up: as long as the page itself waits (LINE_WAIT_MS).
const VOICE_LINE_WAIT: Duration = Duration::from_secs(20);
/// The ceiling on one voice/stt request body (4 MiB).
const VOICE_STT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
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
        // Calls work wherever they can: with no program of one's own named, the release's own, where nothing it needs is missing.
        let (mut settings, calls) = (settings, Arc::<calls::Calls>::default());
        if settings.call_program.is_empty() {
            let release = fleetd_infra::teamstyle::release_root();
            settings.call_program = calls.find(tailnet.is_some(), release.as_deref()).unwrap_or_default();
        }
        let store = BackingStore::new(state_root.clone(), ReadLimits::from_settings(&settings)).with_settings(settings.clone());
        let cache = Arc::new(PageCache::from_settings(&settings));
        let held = Arc::downgrade(&cache);
        fleetd_infra::heap::every_pass(move || held.upgrade().map(|cache| cache.sweep_idle()));
        let fills = Arc::new(FillPool::new(settings.fill_workers, settings.max_memo_entries));
        let metrics = Arc::new(PageMetrics::new(settings.timings_window));
        Ok(Self {
            windows: Arc::new(crate::sessions::windows::Windows::new(&state_root)), window_changes: Mutex::new(()), calls, enrolment: Arc::default(),
            state_root, settings, write_token: token, tailnet, tailnet_name: std::sync::OnceLock::new(), tls_down: std::sync::OnceLock::new(), owner_device: None, device_os: None, lan_bind: None, store, cache, fills, metrics,
            limiter: ConnectionLimiter::new(), authority, writer,
            chat: None, decisions: None, push: None, shared: None, lines: Default::default(), front_health: None, seat_walk: None,
            tasks: None, due_truth: None, task_health: None, child_census: None, roster_sources: None,
            live: crate::live::LiveSources::default(), board_cache: crate::live::BoardCache::default(), unread_cache: Arc::default(), voice_briefing_cache: Mutex::new(None), card_bookings: Default::default(),
            last_dots_gen: AtomicU64::new(0),
            page_window_s_override: AtomicU64::new(f64::NAN.to_bits()),
        }.with_board_cache(crate::live::BoardCache::default()))
    }

    /// Override the rolling page-latency/health window for tests (default 1800 s).
    pub fn set_page_window_s(&self, secs: f64) {
        self.page_window_s_override.store(secs.to_bits(), Ordering::Relaxed);
    }

    fn effective_settings(&self) -> ConsoleSettings {
        let mut s = self.settings.clone();
        let ov = f64::from_bits(self.page_window_s_override.load(Ordering::Relaxed));
        if !ov.is_nan() {
            s.page_window_s = ov;
        }
        s
    }

    /// The address actually bound by the optional LAN listener.
    pub fn with_lan_bind(mut self, ip: IpAddr) -> Self {
        if crate::listen::is_lan_ip(ip) { self.lan_bind = Some(normalize_ip(ip)); }
        self
    }

    /// The local node's MagicDNS name, discovered for the bound tailnet address at startup.
    pub fn with_tailnet_name(self, name: String) -> Self {
        self.note_tailnet_name(&name);
        self
    }

    /// The same name for a console that serves already: Tailscale came up after it. The first name stands.
    pub fn note_tailnet_name(&self, name: &str) {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if self.tailnet.is_some() && crate::listen::validate_name("tailnet DNS name", &name, crate::listen::TAILNET_NAME_SUFFIX).is_ok() {
            let _ = self.tailnet_name.set(name);
        }
    }

    /// The node's name, empty while Tailscale has told none.
    fn tailnet_name(&self) -> &str {
        self.tailnet_name.get().map_or("", String::as_str)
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

    /// The draw's own bytes, under the page: a build only where the draw did not answer from the held page.
    fn note_draw_read(&self, key: &str, from_hold: bool, mark: Option<(u64, u64)>) {
        let read = fleetd_infra::proc::thread_read_delta(mark);
        if from_hold { self.metrics.note_held_read(key, read) } else { self.metrics.note_page_read(key, read) }
    }

    /// Whether `console.village` is on right now, read live so a flip needs no restart. Off is the shipped value, so
    /// turning it off takes the key away: a file that reads and omits it says off, whatever this console started with.
    /// The start setting stands only while the file does not read.
    fn village_enabled(&self) -> bool {
        let path = self.store.global_dir().join("settings.json");
        crate::backing::read_json_document(&path, 4 << 20)
            .map_or(self.settings.village, |(doc, _)| doc.get("console.village").and_then(Value::as_bool) == Some(true))
    }

    fn village_ask(&self, path: &str, signed_in: bool) -> Option<Value> {
        let on = self.village_enabled();
        if !on || !signed_in { return None; }
        let seats = self.read_data(crate::registry::page_by_key("seats")?, "", &Map::new());
        let nodes = crate::registry::page_by_key("nodes").map(|page| self.read_data(&page, "", &Map::new()));
        let read_at = (seats.state == "ok").then(|| crate::home_work::now_s() as f64);
        crate::village::serve_page(path, on, signed_in, &seats, nodes.as_ref(), read_at)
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
        let settings = self.effective_settings();
        read_page_data(
            &self.store, &settings,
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
        // The Machines page's own read and its own hold, so a question starts nothing the page would not.
        let computers = {
            let (store, cache, ttl) = (self.store.clone(), Arc::clone(&self.cache), self.settings.page_ttl_s("nodes"));
            move || {
                let data = cache.get("nodes", ttl).map(|(held, _)| held).unwrap_or_else(|| {
                    let read = Held::from(crate::estate_readers::read_document_named(&store, "node capacity", store.global_path("capacity.json")));
                    if ttl > 0.0 {
                        cache.put("nodes".to_owned(), read.clone());
                    }
                    read
                });
                data.into_inner().facts.remove("document").unwrap_or_default()
            }
        };
        let store = self.store.clone();
        crate::voice_lookups::VoiceLookups {
            computers: Some(Arc::new(computers)),
            commands: None,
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
        format!("{} Ask an agent to set it back to the default, or press them on the computer fleet runs on.", self.route_gap())
    }

    /// Which of the Agents page's buttons its signed-in owner lacks here, why, and what to do; None when he has them all.
    fn missing_buttons(&self, listener: ListenerKind, door: bool) -> Option<String> {
        let routes = &self.settings.write_routes;
        let mut said = Vec::new();
        if !door {
            said.push(format!("Rest, Wake and Relaunch are missing here: {}", self.no_door(listener)));
        }
        if !routes.contains(post::DM) {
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
        (self.settings.tls && self.settings.tls_port != 0 && self.tls_down.get().is_none() && !self.tailnet_name().is_empty())
            .then(|| {
                let outside = self.settings.tls_outside_port;
                crate::listen::https_base(self.tailnet_name(), if outside == 0 { self.settings.tls_port } else { outside })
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
        self.serve_peer(stream, None, addr, listener, &AtomicBool::new(false), self.settings.port).map(drop)
    }

    /// As [`Self::serve_peer`], one request after another on one connection: a new one costs a browser two round trips on
    /// https. Each is admitted and signed in as if the connection were new. Between two it takes no place of
    /// `console.max_connections`, and it ends after [`KEPT_S`], when places get few and when the listener closes.
    pub(crate) fn serve_in_turn(&self, stream: &mut crate::tls::TlsStream, addr: SocketAddr, listener: ListenerKind, closing: &AtomicBool, serving_port: u16) -> io::Result<()> {
        let mut ahead = Vec::new();
        while let Some(read) = self.serve_peer(stream, Some(ahead), addr, listener, closing, serving_port)? {
            ahead = read;
            if !ahead.is_empty() { continue; }
            // One second more than the browser was told, so that a press never meets a connection that is just closing.
            let (_waits, until) = (self.limiter.wait(), Instant::now() + Duration::from_secs(KEPT_S + 1));
            stream.set_read_timeout(Duration::from_millis(100))?;
            let mut chunk = [0; 1024];
            while ahead.is_empty() {
                if closing.load(Ordering::SeqCst) || Instant::now() >= until || !self.limiter.roomy(self.settings.max_connections) { return Ok(()); }
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(()),
                    Ok(n) => ahead.extend_from_slice(&chunk[..n]),
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
                    Err(e) => return Err(e),
                }
            }
            stream.set_read_timeout(self.settings.request_timeout())?;
        }
        Ok(())
    }

    /// As [`Self::handle_peer`], for a listener that raises `closing` when it stops: an open stream ends then, so a restart never waits out `console.stream_hold_s` for a page somebody left open.
    ///
    /// `ahead`: what was read of this request already, on a connection that may stay open; None closes it after the answer.
    /// It answers what was read of the next request, or None when the connection ends. Only a GET that has no body and got
    /// its whole answer leaves one, so nothing a request carries is ever read as another request.
    pub(crate) fn serve_peer<S: Read + Write>(&self, stream: &mut S, ahead: Option<Vec<u8>>, addr: SocketAddr, listener: ListenerKind, closing: &AtomicBool, serving_port: u16) -> io::Result<Option<Vec<u8>>> {
        let may_stay = ahead.is_some();
        let mut source = io::Cursor::new(ahead.unwrap_or_default()).chain(&mut *stream);
        let Some(conn) = self
            .limiter
            .try_admit_connection(self.settings.max_connections)
        else {
            let _ = read_http_head(&mut source, self.settings.max_header_bytes);
            return write_http_response(
                stream,
                HttpResponse::plain(503, "too many connections"),
                false,
            ).map(|()| None);
        };
        let read = read_http_head(&mut source, self.settings.max_header_bytes)?;
        let (rest, _) = source.into_inner();
        match read {
            HeadRead::Head { head, mut leftover } => {
                leftover.extend_from_slice(&rest.get_ref()[rest.position() as usize..]);
                let strict = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls);
                let Ok(request) = parse_http_request(&head) else {
                    return write_http_response(stream, HttpResponse::plain(400, "bad request"), strict).map(|()| None);
                };
                let stays = may_stay && request.method == "GET"
                    && ["content-length", "transfer-encoding", "upgrade"].iter().all(|h| request.header(h).is_none())
                    && request.header("connection").is_none_or(|c| c.eq_ignore_ascii_case("keep-alive"));
                let outcome = {
                    let mut body_stream = leftover.as_slice().chain(&mut *stream).take(if stays { 0 } else { u64::MAX });
                    self.dispatch(&request, &mut body_stream, addr, listener, serving_port)
                };
                match outcome {
                    Dispatch::Response(mut resp) => {
                        resp.pack(&request);
                        let stays = stays && resp.status < 400 && !closing.load(Ordering::SeqCst) && self.limiter.roomy(self.settings.max_connections);
                        if stays { resp.extra_headers.push_str(&stays_open()); }
                        write_http_response(stream, resp, strict)?;
                        return Ok(stays.then_some(leftover));
                    }
                    Dispatch::File(head, file, len) => {
                        write_http_head(stream, &head, len, strict)?;
                        if !head.head_only {
                            io::copy(&mut file.take(len), stream)?;
                        }
                        stream.flush()
                    }
                    Dispatch::Sse {
                        of: (room, said),
                        head_only,
                        max_events,
                        call,
                    } => self.serve_sse(stream, (&room, said), head_only, max_events, closing, call.as_ref()),
                    Dispatch::Line(open) => self.serve_line(stream, *open, closing, conn),
                    Dispatch::Look(look) => self.serve_look(stream, &look, closing),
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
        }.map(|()| None)
    }

    fn dispatch<S: Read>(
        &self,
        request: &HttpRequest,
        body_stream: &mut S,
        addr: SocketAddr,
        listener: ListenerKind,
        serving_port: u16,
    ) -> Dispatch {
        let peer = normalize_ip(addr.ip());
        if request.header("transfer-encoding").is_some() {
            drain_bounded(body_stream, self.settings.max_request_bytes);
            return Dispatch::Response(HttpResponse::plain(
                400,
                "transfer-encoding is not supported",
            ));
        }
        let admitted = self.admitted(addr, listener, request, serving_port);
        if let Some(answer) = self.linked_door(request, body_stream, listener, serving_port, peer, admitted) { return answer; }
        if !admitted {
            drain_content_length(body_stream, request, self.settings.max_request_bytes);
            let here = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls) && request.header("host").is_some_and(|host| self.names_this_door(host, listener, serving_port));
            if let Some(answer) = here.then(|| self.let_out(request, true)).flatten() { return Dispatch::Response(answer); }
            return Dispatch::Response(HttpResponse::plain(
                403,
                refusal_for_listener(listener, peer, self.tailnet.as_ref()),
            ));
        }
        let Some(target) = parse_target(&request.target) else {
            return Dispatch::Response(HttpResponse::plain(400, "bad request"));
        };
        // An agent's hooks sign in as nobody and write nothing here: the route asks only that they are this computer's.
        if target.path == orca::PATH {
            return Dispatch::Response(self.orca_post(request, body_stream, listener, peer));
        }
        if target.path == link::COME && self.has_visitors() { return Dispatch::Response(self.come(request, body_stream, listener, SocketAddr::new(peer, addr.port()))); }
        // On the hub's own address and on the LAN nobody looks a device up: there the owner's session goes first.
        if matches!(listener, ListenerKind::Loopback | ListenerKind::Lan) && asset(&target.path).is_none()
            && !self.authority.valid_owner_session(&cookie_value(request.header("cookie"), "fleet_owner"))
        {
            if let Some(who) = self.by_link(request) { return self.listed_door(who, &target, request, body_stream, listener, peer); }
            if let Some(answer) = self.let_out(request, false) { return Dispatch::Response(answer); }
        }
        if listener == ListenerKind::Lan {
            if let Some(refused) = self.lan_gate(&target, request, body_stream) {
                return Dispatch::Response(refused);
            }
        }
        let remote = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
            && self.owner_device.is_some()
            && (!self.settings.owner_logins.is_empty()
                || !self.settings.write_routes.is_empty());
        // Whether a peer may be a friend (`console.visitors`) hangs on no setting of the owner's sign-in or writes, so that
        // whom `admitted` lets in by that list is known as a friend here too, in a read-only console as well.
        let guests = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls) && self.owner_device.is_some() && self.has_visitors();
        let has_cookie = !cookie_value(request.header("cookie"), "fleet_owner").is_empty();
        let ancillary = matches!(request.method.as_str(), "GET" | "HEAD")
            && (asset(&target.path).is_some() || (target.query.contains_key("part") && !has_cookie && !guests));
        let signs_in = remote && !self.drawn_on_hub(listener, peer) && self.authority.signs_in_owner() && !self.settings.write_routes.is_empty();
        let matched = if (signs_in || guests) && !ancillary && addr.port() != 0 {
            self.lookup_device(SocketAddr::new(peer, addr.port()))
        } else { None };
        // The owner's own device is his, whatever else its browser holds.
        let linked = if guests && !ancillary && !matches!(matched, Some(DeviceMatch::Verified(_) | DeviceMatch::Listed(_))) { self.by_link(request) } else { None };
        let matched = match (matched, linked) {
            // Nothing below this line sees somebody of the owner's list of people.
            (Some(DeviceMatch::Listed(who)), _) | (_, Some(who)) => return self.listed_door(who, &target, request, body_stream, listener, peer),
            // Let in by the look of a moment ago (`admitted`) and nobody now: his time ended between the two, or nobody could
            // be asked. He is not handed on to the pages a listed reader sees.
            (other, None) if guests && !ancillary && !(matches!(other, Some(DeviceMatch::Verified(_))) && !self.settings.owner_logins.is_empty())
                && !self.tailnet.as_ref().is_some_and(|door| door.allowed_peers.contains(&peer)) =>
            {
                drain_content_length(body_stream, request, self.settings.max_request_bytes);
                return Dispatch::Response(self.let_out(request, true).unwrap_or_else(|| HttpResponse::plain(403, refusal_for_listener(listener, peer, self.tailnet.as_ref()))));
            }
            (other, None) => other.filter(|_| signs_in),
        };
        let (device, missing_worker, unidentified) = match matched {
            Some(DeviceMatch::Verified(device)) => (Some(device), None, None),
            Some(DeviceMatch::MissingWorker(worker)) if request.method == "GET" => (None, Some(worker), None),
            Some(DeviceMatch::Unidentified(why)) if request.method == "GET" => (None, None, Some(why)),
            _ => (None, None, None),
        };
        let who = if asset(&target.path).is_some() { Ok(None) } else { self.who(request, listener, peer, device.as_ref()) };
        let Ok(who) = who else { return Dispatch::Response(self.unanswered(request, body_stream)) };
        if let Some(answer) = self.shared_door(request, body_stream, listener, peer, device.as_ref()) { return answer; }
        if request.method == "POST" && [agent_page::LOOK, agent_page::PRESS].contains(&target.path.as_str()) {
            return self.agent_page(&target.path, request, body_stream, listener, SocketAddr::new(peer, addr.port()), device.as_ref());
        }
        if request.method == "POST" {
            let right = post::right(&target.path);
            if target.path.starts_with("/api/window/") || request.header("x-fleet-window").is_some() {
                return Dispatch::Response(self.window_post(&target.path, request, body_stream, addr, listener, device.as_ref()));
            }
            if remote && target.path == device::SIGN_IN {
                drain_content_length(body_stream, request, self.settings.max_request_bytes);
                return Dispatch::Response(self.device_page(request, device.as_ref(), listener));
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
                        if !device.as_ref().is_some_and(|d| self.device_write_no_renew(request, d, listener, right)) {
                            drain_content_length(body_stream, request, self.settings.max_request_bytes);
                            return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in on an enrolled owner device and reload."})));
                        }
                        None
                    } else {
                        let Some(cookie) = device.as_ref().and_then(|d| self.device_write(request, d, listener, right)) else {
                            drain_content_length(body_stream, request, self.settings.max_request_bytes);
                            return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in on an enrolled owner device and reload."})));
                        };
                        Some(cookie)
                    }
                } else {
                    if let Some(why) = self.write_refusal(request, peer, right) {
                        drain_content_length(body_stream, request, self.settings.max_request_bytes);
                        return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":why,"code":"not_the_owners_page"})));
                    }
                    None
                };
                let Some(who) = who else {
                    drain_content_length(body_stream, request, self.settings.max_request_bytes);
                    return Dispatch::Response(HttpResponse::json(403, serde_json::json!({"error":"Sign in and reload."})));
                };
                let mut response = self.answer_write(&target.path, request, body_stream, addr, device.as_ref(), listener, who);
                if let Some(cookie) = renewal.filter(|_| target.path != device::SIGN_OUT) {
                    response.extra_headers.push_str(&format!(
                        "Set-Cookie: {}\r\n",
                        cookie_for_listener(&cookie, listener)
                    ));
                }
                return Dispatch::Response(response);
            }
            drain_content_length(body_stream, request, self.settings.max_request_bytes);
            return Dispatch::Response(method_not_allowed_405());
        }
        if request.method != "GET" && request.method != "HEAD" {
            return Dispatch::Response(method_not_allowed_405());
        }
        if remote && request.method == "GET" && device::control_get(&target.path) {
            return Dispatch::Response(self.controls_response(&target, request, device.as_ref(), listener));
        }
        if let Some(location) = self.canonical_redirect(request, listener, peer, who.is_some()) {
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
        self.answer_page(&target, request, peer, listener, who.as_ref(), device.as_ref(), missing_worker.as_deref(), unidentified)
    }

    #[allow(clippy::too_many_arguments)]
    fn answer_page(
        &self,
        target: &Target,
        request: &HttpRequest,
        peer: IpAddr,
        listener: ListenerKind,
        who: Option<&Person>,
        device: Option<&OwnerDevice>,
        missing_worker: Option<&str>,
        unidentified: Option<&str>,
    ) -> Dispatch {
        if let Some((content_type, keep, bytes)) = asset(&target.path) {
            let manifest_at = target
                .path
                .strip_prefix("/v/")
                .map_or(target.path.as_str(), |rest| rest.find('/').map_or("", |at| &rest[at..]));
            let body = if manifest_at == "/manifest.webmanifest" { assets::manifest(&self.settings.name) } else { bytes.to_vec() };
            return Dispatch::Response(HttpResponse {
                status: 200, content_type: content_type.into(), body, extra_headers: keep.to_owned(), head_only: request.method == "HEAD",
            });
        }
        let is_json = target.query.get("format").and_then(Value::as_str) == Some("json");
        let reads = holds(who, Some(To::ReadPage));
        let renewal = device.and_then(|d| self.device_cookie(request, d, Some(To::ReadPage)));
        let on_hub = self.drawn_on_hub(listener, peer);
        let limited = on_hub && request.header("x-fleet-window").is_some();
        // Another person than the owner reads the chat, and in it what is his (`ChatPage::eyes`). Every other page tells what the
        // owner and his agents write to each other and knows no second reader: there he reads what anybody reads who is not signed in.
        let person = who.filter(|who| !Viewer::of(who).is_owner());
        let knows_him = person.is_none() || target.path == "/chat" || ["/chat/", crate::chat_image::PATH].iter().any(|at| target.path.starts_with(at));
        let by = self.chat.as_deref().map(|chat| chat.eyes(person.unwrap_or(&local_owner())));
        let owner_ok = knows_him && !limited && (renewal.is_some() || (listener == ListenerKind::Loopback && reads));
        // Only HTML gets a request-specific projection. JSON, parts and held
        // data never share controls between an owner, a reader and a window.
        let window = if limited && !is_json && !target.query.contains_key("part") {
            self.active_window(request).filter(|w| w.kind == WindowKind::Tab || self.call_reads(target))
        } else { None };
        let call = window.as_ref().filter(|w| w.kind == WindowKind::Call);
        // Who may read what the agents say and work on, on every address below: whoever may answer on On you, on his device
        // or in a window he approved, and the owner on the LAN, where lan_gate lets nobody else in.
        let signed_in = owner_ok || window.is_some() || (knows_him && listener == ListenerKind::Lan && reads);
        if target.path == crate::window_view::PATH && request.method == "GET" && signed_in && call.is_none() {
            let Some(view) = self.decisions.as_ref().and_then(|d| d.window_view()) else { return Dispatch::Response(HttpResponse::plain(404, "no such page")) };
            let seat = target.query.get("seat").and_then(Value::as_str).unwrap_or("").trim();
            let home = self.store.user_home();
            let own = home.as_deref().and_then(crate::home_path::login);
            let answer = view.look(seat, target.query.contains_key("anew"), &|screen| self.store.screened(seat, screen).map(|text| crate::home_path::drawn(text, own, false)));
            let mut response = HttpResponse::json(200, answer);
            response.extra_headers.push_str("Cache-Control: no-store\r\n");
            return Dispatch::Response(response);
        }
        if target.path.starts_with("/api") {
            if let Some(body) = self.village_ask(&target.path, signed_in && call.is_none()) {
                return Dispatch::Response(HttpResponse::json(200, body));
            }
            return Dispatch::Response(HttpResponse::plain(404, "no such page"));
        }

        // Our own calling app, for a signed-in device of the owner alone; for anyone else there is no such page.
        if let Some((mut head, file, len)) = renewal.as_ref().filter(|_| person.is_none()).and_then(|_| calls::own_download(&self.store.global_dir(), &target.path)) {
            head.head_only = request.method == "HEAD";
            return Dispatch::File(head, file, len);
        }
        // /node-history is no PAGES row: it leads to /nodes and serves the history and box-kpis documents.
        if (target.path == crate::node_history::DATA_PATH || target.path == crate::box_kpis::DATA_PATH) && !signed_in {
            return Dispatch::Response(crate::signed::refusal());
        }
        if let Some(resp) = crate::box_kpis::serve(&target.path, &self.settings, request.method == "HEAD") {
            return Dispatch::Response(resp);
        }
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
                body: crate::render::door_shell("No page", "", &self.settings.name, main).into_bytes(),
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
            let Some(arg) = self.chat.as_deref().zip(by.as_ref()).map_or(Some(arg.clone()), |(chat, by)| chat.place(by, &arg)) else {
                return Dispatch::Response(HttpResponse::plain(404, "no such room"));
            };
            let max_events = target
                .query
                .get("max_events")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok());
            return Dispatch::Sse {
                // An agent's lane also moves when the agent speaks in its own session; that is told to whom its words are drawn.
                of: (arg, target.query.get("said").and_then(Value::as_str).and_then(|n| n.parse().ok()).filter(|_| person.is_none() && (owner_ok || (window.is_some() && call.is_none())))),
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
            "chat" => self.chat.is_some() && self.settings.write_routes.contains(if call.is_some() { post::DM } else { post::CHAT }),
            "on-you" => self.decisions.is_some() && self.settings.write_routes.contains(post::VERDICT),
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
                let html = shown(render_part_html(page, part, &data, &self.settings, &target.query));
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
        // The hold is the owner's page: what another person reads is read for him alone, and never kept for anybody.
        let held = ttl_s > 0.0 && !(is_json && page.key == "chat") && !signing_fresh && person.is_none();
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
            let data = match (&self.chat, &by) {
                (Some(chat), Some(by)) if person.is_some() && page.key == "chat" => chat_data(chat.read_as(by, &arg, &asked, &self.settings)),
                _ => self.read_data_tracking(page, &arg, &asked, Some(&inline_cold)),
            };
            (data.into(), 0, None, false, inline_cold.get())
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
        if signed_in && page.key == "work" && !is_json && target.query.get("tab").and_then(Value::as_str) == Some("unify") {
            data.facts.insert("unify".into(), crate::work_page::unify_fact(&self.store.global_dir(), &self.settings));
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
        } else if let (Some(chat), Some(by), "chat") = (&self.chat, &by, page.key) {
            let opened = data.facts.get("room").is_some_and(Value::is_object);
            if opened { chat.controls(&mut data.facts, &self.settings, by); }
            if opened {
                if call.is_none() && person.is_none() { self.add_exchanges(&mut data.facts); }
                // A window writes what a call writes, and its search is none of that.
                if window_write { data.facts.insert("window".into(), Value::Bool(true)); data.facts.remove("find"); }
                if !self.settings.write_routes.contains(post::REACT) { data.facts.remove("reacts"); }
                if !self.settings.write_routes.contains(post::CHAT_QUIET) {
                    if let Some(Value::Object(room)) = data.facts.get_mut("room") { room.remove("mute"); }
                }
                if !self.settings.write_routes.contains(post::CHAT_VOTE) {
                    if let Some(Value::Object(room)) = data.facts.get_mut("room") { room.insert("vote_write".into(), Value::Bool(false)); }
                }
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
            self.note_draw_read(page.key, from_hold, read_mark);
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
            false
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
        if matches!(page.key, "sessions" | "projects") && owner_ok && door.is_none() {
            let why = if self.settings.write_routes.is_empty() { self.no_door(ListenerKind::Loopback) }
                else if listener == ListenerKind::Loopback { "Changes are not set up on this computer, so this page only reads. Ask an agent to set them up.".to_owned() }
                else { "The presses of this page are on the computer fleet runs on.".to_owned() };
            data.facts.insert("no_door".into(), Value::from(why));
        }
        let tray = (page.key == "sessions").then(|| crate::pages_tail::tray_cut(&target.query, self.settings.tray_max));
        let query = tray.as_ref().unwrap_or(&target.query);
        let can_dm = !read_only && self.settings.write_routes.contains(post::DM);
        let can_picture = can_dm && self.settings.write_routes.contains(CHAT_IMAGE_PATH);
        let press = owner_ok && !read_only && token.is_some() && if device.is_some() { self.default_inline_policy() } else { !self.settings.write_routes.is_empty() };
        // A fleet that never had a project has written no registry: the signed-in owner reads that as none yet, with the
        // form for the first. Everyone else, and a registry that does not read, is told it is not known.
        if page.key == "projects" && press && !target.query.contains_key("project") {
            let global = self.store.global_dir();
            if !global.join("registry.json").exists() && !fleetd_seats::team::authored_path(&global).exists() {
                data.state = "ok".into();
                data.sources.clear();
                data.facts.insert("document".into(), serde_json::json!({"projects": {}, "rows": [], "age_s": 0}));
            }
        }
        let mut main = if chat_page {
            let mut facts = data.facts.clone();
            if !read_only && call.is_none() && !facts.get("room").is_some_and(Value::is_object) {
                if let (Some(chat), Some(by)) = (&self.chat, &by) { chat.controls(&mut facts, &self.settings, by); }
                if window_write { facts.remove("find"); }
            }
            if let Some(by) = by.as_ref().filter(|_| signed_in && call.is_none()) {
                self.add_agents(&mut facts, by);
                if person.is_none() { self.add_doing(&mut facts); }
            }
            self.count_presence(&mut facts);
            Some(crate::chat::draw(&Value::Object(facts)))
        } else if on_you_page {
            // After the shared hold and JSON exits. A window approved to read
            // the page does not identify its reader as the local room owner.
            if (owner_ok || listener == ListenerKind::Lan) && crate::look::tab_on(&crate::decisions::TABS, &target.query) == "now" {
                if let Some(store) = &self.decisions { store.add_room_questions(&mut data); }
            }
            Some(crate::decisions::draw_on_you_with(&data, &self.settings, &target.query))
        } else if page.key == "health" {
            Some(crate::health_page::draw(&data, &target.query))
        } else if page.key == crate::activity_page::PAGE.key {
            Some(crate::activity_page::draw(&data, page.path, &target.query, &self.settings))
        } else if page.key == "seats" {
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
            let nodes = || -> Option<PageData> {
                let nodes_page = crate::registry::page_by_key("nodes")?;
                let ttl = self.settings.effective_ttl_s(nodes_page.key, gauge);
                let held = self.cache.get(nodes_page.key, ttl).map(|(d, _)| d);
                let data = held.unwrap_or_else(|| {
                    let read = Held::from(self.read_data(nodes_page, "", &Map::new()));
                    if self.settings.page_ttl_s(nodes_page.key) > 0.0 {
                        self.cache.put(nodes_page.key.to_owned(), read.clone());
                    }
                    read
                });
                Some(data.into_inner())
            };
            let reads = crate::pages_people_trace::SeatsReads { places: &places, tasks: &|| crate::home_work::task_rows(self.tasks.as_ref()), open_rows: &|| self.tasks.as_ref().map(|f| f()), lane: &lane, pressed: &|seat| self.decisions.as_ref().and_then(|d| d.pressed(seat)),
                chart: &|project| self.waited_chart(project, data.facts.get("records"), self.settings.effective_ttl_s("seats", gauge)), owner: self.decisions.as_ref().map_or("", |d| d.owner_name()), ask_label: self.settings.owner_ask_label.trim(),
                waits: &|| self.decisions.as_ref().ok_or_else(String::new)?.waiting_titles(&self.settings).map(|all| all.into_iter().map(|(_, title, seat)| (title, seat)).collect()),
                nodes: &nodes,
                village: self.village_enabled(),
                global: Some(&self.store.global_dir()) };
            let hand = crate::look_seats::Hand { door: door.as_deref(), can_dm, can_picture, signed_in, missing: missing.as_deref(), press };
            Some(crate::pages_people_trace::draw_seats_page(own.as_ref().unwrap_or(&data), hand, &target.query, &zone, &reads))
        } else if page.key == "signing" {
            let hold_s = self.settings.signing_seats_ttl_s + self.settings.effective_ttl_s(page.key, gauge);
            Some(crate::pages_tail::draw_signing_page(&data, &target.query, &crate::render::display_zone(&self.settings), true, hold_s))
        } else if page.key == crate::due_truth::PAGE.key {
            Some(crate::due_truth::draw(&data))
        } else if page.key == "home" {
            // The tab of all tiles names no agent's words, so it reads none.
            // Where Agents would press in place so does Home; elsewhere the press is a link to the agent's own page.
            let in_place = press && (device.is_some() || self.authority.signs_in_owner());
            let hand = crate::look_seats::Hand { door: in_place.then_some(device::CONTROLS), can_dm, can_picture, signed_in, missing: None, press };
            let to = target.query.get("to").and_then(Value::as_str).unwrap_or_default();
            let going = if signed_in && crate::home_work::shows_now(&target.query) { self.going(to, hand) } else { Vec::new() };
            let mut home = crate::home_work::draw_home(&data, door.as_deref(), &target.query, &self.settings, signed_in.then_some(&going));
            if signed_in {
                // Only what reads as not done: a registry or a list of phones that does not read asks for nothing.
                let no_project = match crate::backing::read_json_document(&self.store.global_dir().join("registry.json"), 8 << 20) {
                    Ok((registry, _)) => registry["projects"].as_object().is_some_and(serde_json::Map::is_empty),
                    Err(why) => matches!(why, crate::backing::ReadError::NotFound),
                };
                let no_phone = device.is_some() && self.push.as_ref().is_some_and(|hub| !hub.ready()) && self.settings.write_routes.contains(crate::push::PATH);
                home = home.replacen("<h2>How it is going</h2>", &format!("{}<h2>How it is going</h2>", crate::look_home::to_set_up(no_project, no_phone)), 1);
            }
            Some(home)
        } else if page.key == "nodes" {
            let node_press = owner_ok && listener == ListenerKind::Loopback && token.is_some();
            // Only this page asks fab for its bookings; a tab other than Boxes draws none of them.
            let bookings = (!matches!(target.query.get("tab").and_then(Value::as_str), Some("queue" | "holds" | "readings")))
                .then(|| crate::estate_readers::card_bookings(&self.store, &self.card_bookings));
            Some(crate::nodes_page::draw(&data, &self.settings, &target.query, node_press, signed_in, bookings.as_ref()))
        } else if page.key == "map" {
            Some(crate::map_page::draw(&data, &target.query))
        } else if page.key == "rainbow-compact" {
            Some(crate::rainbow_compact::draw(&data, &self.settings))
        } else if page.key == "climbs" {
            Some(crate::climbs_page::draw(&data, signed_in, &self.settings))
        } else if matches!(page.key, "guards" | "choices") {
            Some(if page.key == "guards" { crate::guards_page::draw(&data, press) } else {
                crate::choices_page::draw(&data, press, target.query.get("project").and_then(Value::as_str).unwrap_or_default(), &crate::render::display_zone(&self.settings))
            })
        } else if page.key == "sessions" {
            Some(crate::pages_tail::draw_sessions_page(&data, door.as_deref(), query))
        } else if page.key == "projects" && crate::project_rules::asked(&target.query) && owner_ok {
            let project = target.query.get("project").and_then(Value::as_str).map(str::trim).unwrap_or_default();
            let press = press && self.settings.write_routes.contains(post::PROJECTS_RULE);
            self.chat.as_ref().zip(by.as_ref()).and_then(|(chat, by)| chat.house_rules(by, project, press)).or_else(|| Some(String::new()))
        } else if let Some(row) = (page.key == "projects").then(|| crate::pages_ops_supply::named(&data, &target.query)).flatten() {
            // The row names its repo itself: a visitor's row holds no folder to take it from.
            let repo = row["land"]["repo"].as_str().unwrap_or_default();
            let land = crate::estate_readers::last_land(&self.store, target.query["project"].as_str().unwrap_or_default().trim(), repo);
            let hand = crate::look_seats::Hand { door: door.as_deref(), can_dm, can_picture, signed_in, missing: None, press };
            let rules = owner_ok && crate::project_rules::keeps(self.shared.as_ref(), &self.store.global_dir(), target.query["project"].as_str().unwrap_or_default().trim());
            let mut body = crate::pages_ops_supply::draw_project(&data, row, land, |seat| self.chat.as_ref().is_none_or(|chat| chat.reads(seat)), hand, rules);
            // Not in shared page facts. A viewer, a LAN listener and a signed-in window are not the owner.
            if owner_ok && !crate::signed::withheld(&data) {
                if let Some(at) = body.find(crate::project_lead::HERE) {
                    let project = target.query["project"].as_str().unwrap_or_default().trim();
                    body.insert_str(at, &crate::activity_lanes::member_use::draw(&self.store.global_dir(), project, &crate::render::display_zone(&self.settings)));
                }
            }
            Some(body)
        } else {
            crate::render::draw_page(page, &data, &target.query, page_write, door.as_deref(), &self.settings, signed_in)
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
            let looks = ["q", "setting", "area", "changed", "page"].iter().any(|k| target.query.get(*k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty()));
            if page.key == "settings" && owner_ok && !looks && target.query.get("product").and_then(Value::as_str) != Some("fab") {
                if let Some(hub) = &self.push {
                    body.push_str(&hub.notice_table());
                }
                let push_key = self.push.as_ref().filter(|_| device.is_some() && token.is_some() && self.settings.write_routes.contains(crate::push::PATH)).map(|h| h.public_key_b64());
                let door = self.authority.door_url().filter(|_| device.is_none());
                let here = crate::places::Here { device: device.map(|d| d.name.as_str()), door: door.as_deref(), push_key,
                    speaks: self.chat.as_ref().is_some_and(|c| c.speaks(&self.settings)) };
                let probed: Result<Vec<Value>, String>;
                let programs = match data.facts.get("programs").and_then(Value::as_array) {
                    Some(list) => Ok(list.as_slice()),
                    None => {
                        probed = crate::places::programs(&self.store);
                        probed.as_deref().map_err(String::as_str)
                    }
                };
                // Under the find box, which a phone would not show him below these lines. A page that did not read has none.
                let at = body.find(crate::pages_tail::FIND_END).map_or(0, |at| at + crate::pages_tail::FIND_END.len());
                body.insert_str(at, &crate::places::draw(&here, programs));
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
                let cap = self.decisions.as_ref().map(|d| crate::owner_forms::CapClock::new(crate::owner_reads::cap_zone(d)));
                if let Some(panel) = crate::owner_forms::panel(page.key, query, device.is_none(), &read, cap) {
                    let sheet = body.find("<section class=\"sheet\"").and_then(|at| body[at..].find('>').map(|end| at + end + 1));
                    // A project's forms are set once, so they stand in the fold at the end of its page.
                    let fold = body.find(crate::pages_ops_supply::SET_ONCE).map(|at| at + crate::pages_ops_supply::SET_ONCE.len());
                    body.insert_str(fold.or(sheet).unwrap_or(0), &panel);
                }
            }
            if page.key == "projects" && press && !target.query.contains_key("project") {
                for (mark, open) in [(crate::pages_ops_supply::ADD_FIRST, true), (crate::pages_ops_supply::ADD_MORE, false)] {
                    *body = body.replace(mark, &crate::pages_ops_supply::add_form(open));
                }
            }
            if page.key == "projects" && press && body.contains(crate::project_lead::HERE) {
                if let (Some(store), Some(project)) = (self.decisions.as_ref(), target.query.get("project").and_then(Value::as_str)) {
                    let project = project.trim();
                    let (offer, pending) = crate::project_lead::offer(store, project, |seat| self.chat.as_ref().is_some_and(|chat| chat.unheard(seat)));
                    *body = body.replace(crate::project_lead::HERE, &offer);
                    if let Some((seat, after)) = pending {
                        let write = format!(r#"<form id="write" data-write="dm" data-seat="{}""#, crate::render::esc(&seat));
                        *body = body.replace(&write, &format!(r#"<p class="sub">It reads this once it has {after}.</p>{write}"#));
                    }
                }
            }
            if page.key == "seats" && device.is_some() && !read_only && self.settings.write_routes.contains(crate::decisions::PANE_PRESS) {
                let seat = target.query.get("seat").and_then(Value::as_str).unwrap_or_default().trim();
                *body = body.replace(crate::look_seats::WINDOW_PRESS, &crate::look_seats::window_press(seat));
            }
            if press && matches!(page.key, "projects" | "seats") && body.contains(crate::stop_press::HERE) {
                use crate::stop_press::Whom;
                let named = |key: &str| target.query.get(key).and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
                let whom = match (named("seat").filter(|_| page.key == "seats"), named("project")) {
                    (Some(seat), _) => Some(Whom::Seat(seat)),
                    (None, Some(project)) => Some(Whom::Project(project)),
                    // A project's page that names none draws no button for all.
                    (None, None) => (page.key == "seats").then_some(Whom::All),
                };
                if let (Some(store), Some(whom)) = (self.decisions.as_ref(), whom) {
                    *body = body.replace(crate::stop_press::HERE, &crate::stop_press::draw(store, page.key, whom, target.query.contains_key("stop")));
                }
            }
            // The answer to what he asked an expert, read for the signed-in owner alone.
            if page.key == "experts" && can_exp {
                if let (Some(store), Some(id)) = (self.decisions.as_ref(), target.query.get("ask").and_then(Value::as_str).filter(|id| !id.starts_with('-'))) {
                    *body = body.replacen("<h2>Library</h2>", &format!("{}<h2>Library</h2>", crate::owner_writes::expert_answer(store, id)), 1);
                }
            }
            // Where the project's page shows the step that starts this agent, its own page links there and names no command.
            if page.key == "seats" && press {
                if let (Some(store), Some(seat)) = (self.decisions.as_ref(), target.query.get("seat").and_then(Value::as_str)) {
                    let said = crate::pages_people_trace::reason_html(&crate::backing::never_started_reason(seat), 160);
                    let record = body.contains(&said).then(|| fleetd_seats::record::record_read(store.state_root(), seat).ok().flatten()).flatten();
                    let project = record.as_ref().and_then(|r| r.get("project")?.as_str());
                    if let Some(project) = project.filter(|p| crate::project_lead::offer(store, p, |_| false).1.is_some_and(|(own, after)| own == seat && after == "started")) {
                        let link = format!(r#"Added and never started. <a href="/projects?project={}">Start it on its project's page</a>."#, crate::pages_b2::qenc(project));
                        *body = body.replace(&said, &link);
                    }
                }
            }
            if owner_ok && matches!(page.key, "home" | "on-you") {
                let away = self.decisions.as_ref().map(|d| d.read_posture()["away"]["state"].as_str().unwrap_or("unknown").to_owned());
                // On You opens with what waits for him.
                let at = if on_you_page { body.len() } else { 0 };
                body.insert_str(at, &away_line(device.is_some(), away.as_deref().filter(|_| may)));
                body.insert_str(at, &unmapped_note(device.map_or(&[], |d| &d.unmapped)));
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
            if who.is_none() && read_only && window.is_none() && matches!(page.key, "home" | "on-you") { body.insert_str(0, &self.linked_card()); }
        }
        let script = if chat_page { CHAT_SCRIPT.as_str() }
            else if on_you_page && !read_only && token.is_some() { DECIDE_SCRIPT.as_str() }
            else if page.key == "seats" { if !read_only && token.is_some() { SEATS_SCRIPT.as_str() } else { SHELL_SCRIPT.as_str() } }
            else if page.key == "home" { HOME_SCRIPT.as_str() }
            else if page.key == "nodes" { NODES_SCRIPT.as_str() }
            else { SHELL_SCRIPT.as_str() };
        let script = assets::script(script, page, main.as_deref());
        let card = target.query.get("card").and_then(Value::as_str).filter(|c| {
            !c.is_empty()
                && c.len() <= 128
                && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        });
        // The rendered write token decides, not the raw one: actuators/experts/models strip it
        // on read-only pages.
        let rendered_token = if matches!(page.key, "actuators" | "experts" | "models") && !page_write {
            None
        } else {
            token
        };
        // The forms' look goes with a page that holds one, and with his Agents page: a row's buttons make one, and the row comes later.
        let presses = main.as_deref().is_some_and(|m| m.contains(" data-press=\"") || (page.key == "seats" && (rendered_token.is_some() || m.contains(" data-act=\""))) || (page.key == "home" && m.contains("data-act=\"resume\"")));
        let style = assets::style(page, main.as_deref(), chat_page, on_you_page, presses);
        // The theme, chosen by anybody who reads, is kept in the browser for a year.
        let asked = target.query.get("theme").and_then(Value::as_str).filter(|_| !cross_nav).and_then(crate::render::theme_key);
        if let Some(key) = asked {
            let kept = cookie_for_listener(&format!("theme={key}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly"), listener);
            extra_headers.push_str(&format!("Set-Cookie: {kept}\r\n"));
        }
        let theme = asked.or_else(|| crate::render::theme_key(&cookie_value(request.header("cookie"), "theme"))).unwrap_or("");
        // No draw waits for the walk of the rooms: the last count, and a new walk beside.
        // Another person's is counted for him at his draw: the hold is the owner's.
        let unread = match (&self.chat, &by) {
            (Some(chat), Some(by)) if person.is_some() => Some(chat.unread_summary(by, self.settings.chat_unread_cap, &Mutex::default())),
            (chat, _) => { let held = chat.as_deref().and_then(|c| c.unread_held(&self.unread_cache)); self.renew_unread(); held }
        };
        let chat_badge = unread.as_ref().and_then(UnreadSummary::badge);
        let total = unread.as_ref().map(UnreadSummary::total);
        let mentions = unread.as_ref().map_or(0, |u| u.mentions);
        let beacon = (unread.as_ref().map_or(0, |u| u.unread as u64), mentions as u64);
        let badge_pair = chat_badge.as_deref().map(|b| [("chat", b)]);
        let render_opts = RenderOptions {
            write_token: rendered_token,
            advanced: effective_adv, read_only, main: main.as_deref(), style: &style, script: &script,
            reading_only_notice: on_hub && !owner_ok && window.is_none(), beacon,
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
        if owner_ok && device.is_some() && person.is_none() {
            self.add_call_line(&mut html);
        }
        if signed_in && !gauge && status == 200 { self.count_open(page.key, request); }
        let weight = page_weight(&html);
        self.metrics.record_overweight(page.key, over_budget(&self.settings.budgets, page.key, &weight));
        self.metrics.note_page_wall(page.key, began.elapsed().as_secs_f64() * 1000.0, Some(0.0), gauge, cold_fill);
        self.note_draw_read(page.key, from_hold, read_mark);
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
            "<style>.oncall{{grid-column:1/-1;max-width:none;flex:none;display:flex;justify-content:flex-start;align-items:center;gap:12px;margin:0 0 8px;padding:6px 0;border-bottom:1px solid var(--bad);color:var(--bad);font-weight:700;font-variant-numeric:tabular-nums}}main[data-page=chat]>.oncall{{padding-inline:12px}}main:not([data-page=chat])>.oncall{{position:sticky;top:var(--bar);z-index:4;background:var(--bg)}}.oncall button{{padding:6px 14px;font:inherit;color:var(--bad);background:none;border:1px solid;border-radius:8px}}</style>\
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


    fn read_part(&self, page: &Page, part: &str) -> PageData {
        if page.key == "signing" && part == "receipts" {
            return self.store.read_signing_receipts();
        }
        // The page's own read, so a fold says what the page above it counted.
        self.read_data(page, "", &Map::new())
    }

    /// A place among the open streams of his pages with the head of its answer written; none when all are taken, and then that is answered.
    fn stream_place<S: Write>(&self, stream: &mut S) -> io::Result<Option<crate::listen::StreamGuard>> {
        let Some(place) = self.limiter.try_admit_stream(self.settings.max_streams()) else {
            let msg = format!(
                "too many open streams: console.max_connections less {} kept for pages",
                self.settings.stream_page_slots
            );
            return write_http_response(stream, HttpResponse::plain(503, &msg), false).map(|()| None);
        };
        wire::stream_head(stream)?;
        Ok(Some(place))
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
        let Some(_stream_guard) = self.stream_place(stream)? else { return Ok(()) };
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
    fn add_agents(&self, facts: &mut Map<String, Value>, by: &Eyes) {
        if facts.get("dms") != Some(&Value::Bool(true)) { return; }
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(self.held_seats().as_ref())) else { return };
        chat.his_agents(facts, &agents, &self.store.global_dir(), self.settings.chat_rooms_shown, by);
        // An agent's own session holds what the owner types there: another person reads its answers in his lane.
        if !by.whose.is_owner() { return; }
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

    /// Home's agents, each with what it last said has changed and what it said to him: first those he has not answered, the
    /// newest first, then in the order Chat lists them. Only on a draw for a reader who is signed in, and never in the held
    /// page: the words are the agents' own sessions. `to` is the one whose row the address opens.
    fn going(&self, to: &str, hand: crate::look_seats::Hand<'_>) -> Vec<crate::look_home::Going> {
        // Home's own read keeps the Agents page's fresh; a draw asks for no other.
        let held = self.cache.get("seats", f64::MAX).map(|(held, _)| held);
        let (Some(chat), Some(agents)) = (self.chat.as_deref(), self.agents_here(held.as_ref())) else { return Vec::new() };
        let global = self.store.global_dir();
        let first = chat.first_agents(&agents, &global, crate::home_work::AGENTS_READ);
        let nothing = PageData::ready(Vec::new(), Map::new());
        let mut rows = crate::pages_people_trace::going_of(held.as_deref().unwrap_or(&nothing), &first, &self.board_cache.held().map(|board| crate::live::free_places(&board)).unwrap_or_default(), |seats| self.store.statuses(seats), &crate::render::display_zone(&self.settings), &global, hand);
        let wrote = chat.wrote_last(&agents);
        for row in &mut rows {
            let Some(oldest) = row.said.last() else { continue };
            row.wrote = chat.wrote_at(&row.seat, &wrote, oldest.at);
            if row.seat == to { row.open = Some(if hand.can_dm { crate::look_seats::write_box(to, hand) } else { String::new() }); }
        }
        rows.sort_by(|a, b| b.waits().total_cmp(&a.waits()));
        rows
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

    #[allow(clippy::too_many_arguments)]
    fn answer_write<S: Read>(
        &self,
        path: &str,
        request: &HttpRequest,
        body_stream: &mut S,
        addr: SocketAddr,
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
        who: Person,
    ) -> HttpResponse {
        let from = Sender { who, from: device.map_or(SentFrom::Hub, |_| SentFrom::Device), name: device.map(|d| d.name.clone()) };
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
        } else if path == crate::guards_page::ROUTE && fields.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with(crate::linked::ID)) {
            // Which projects' people may sign in here: this console alone knows the address that their site sends them back to.
            let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
            let (status, body) = match &self.decisions {
                _ if !holds(Some(&from.who), Some(To::PressGuard)) => (403, serde_json::json!({"error": "You are signed in, but this is not yours to change."})),
                Some(store) => crate::linked::press(store, fields, &self.sign_in_address()).map_or_else(|refused| refused, |said| (200, said)),
                None => (503, serde_json::json!({"error": "this console has no settings bound"})),
            };
            HttpResponse::json(status, body)
        } else if let Some(named) = Some(&from).filter(|from| holds(Some(&from.who), Some(To::PressGuard))).and_then(|_| self.with_account(path, fields)) {
            match named {
                Ok(payload) => self.dispatch_write(path, payload, from),
                Err(why) => HttpResponse::json(400, serde_json::json!({"error": why})),
            }
        } else if let Some(line) = link::asked(path, fields).filter(|_| from.is_his()) {
            self.new_link(line)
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
                    if let Some(cookie) = self.device_cookie(request, d, post::right(path)) {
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
        } else if path == crate::decisions::PANE_PRESS {
            let (Some(d), Some(store)) = (device, &self.decisions) else {
                return HttpResponse::json(403, serde_json::json!({"error":"Press this on a device where you are signed in. Nothing was typed."}));
            };
            let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
            let (status, mut body) = store.press_in_pane(fields);
            // Who pressed is the login this device signed in with. Words that went in are kept as that person's: the first of
            // console.owner_logins speaks as the owner, anyone else stands in the history of writes under their own login.
            let login = d.binding.rsplit_once('/').map_or(d.binding.as_str(), |(login, _)| login);
            let of = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or("").chars().take(200).collect::<String>();
            let typed = body.get("line").and_then(Value::as_str).map(str::to_owned);
            if let (Some(line), Some(chat)) = (&typed, &self.chat) {
                if self.settings.owner_logins.first().is_some_and(|first| first == login) {
                    if let Err(why) = chat.keep_window_words(&of("seat"), line, &from) {
                        body["said"] = serde_json::json!(format!("{} It was not kept in the record of your words ({why}).", body["said"].as_str().unwrap_or("")));
                    }
                }
            }
            let what = match (&typed, fields.get("line").and_then(Value::as_str)) {
                (Some(line), _) => format!("line of {} characters: {line}", line.chars().count()),
                (None, Some(line)) => format!("line of {} characters, not typed", line.chars().count()),
                (None, None) => format!("key {}", of("key")),
            };
            return self.with_write_receipt(path, HttpResponse::json(status, body), &format!("{} \u{b7} {} \u{b7} {what}", d.binding, of("seat")));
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
                chat.voice_warm(window);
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
        // RAII Drop guard guarantees cache and walk-cache invalidation after the write even if writer errors or panics.
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path)
            .with_walks_root(self.store.root().to_path_buf());
        if let Some(fields) = payload.as_object() {
            let answer = self.chat.as_ref().and_then(|chat| chat.answer_post(path, fields, Some(&from)))
                .or_else(|| self.decisions.as_ref()?.handle_post_from(path, fields, Some(&from)));
            if let Some((status, body)) = answer { return HttpResponse::json(status, body); }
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

    pub fn write_refusal(&self, request: &HttpRequest, peer: IpAddr, right: Option<To>) -> Option<&'static str> {
        if let Err(reason) = self.check_loopback_page(request, peer) { return Some(reason); }
        let token = cookie_value(request.header("cookie"), "fleet_owner");
        let who = self.session(&token, None).ok().flatten();
        if who.is_none() {
            return Some("a write carries the owner's session cookie; sign in on your door first");
        }
        if !holds(who.as_ref(), right) {
            return Some("You are signed in, but this is not yours to change.");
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
        match self.session(&cookie_value(request.header("cookie"), "fleet_owner"), None) {
            Ok(who) if holds(who.as_ref(), Some(To::ReadPage)) => return None,
            Ok(_) => {}
            Err(Unanswered) => return Some(self.unanswered(request, body_stream)),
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

    /// Who sits there: on his device, on the hub's own address or on the LAN. A reader and a window on the hub are nobody.
    fn who(&self, request: &HttpRequest, listener: ListenerKind, peer: IpAddr, device: Option<&OwnerDevice>) -> Result<Option<Person>, Unanswered> {
        let here = match listener {
            ListenerKind::Loopback => is_loopback_peer(peer),
            ListenerKind::Lan => true,
            ListenerKind::Tailnet | ListenerKind::TailnetTls => device.is_some(),
        };
        if !here { return Ok(None); }
        self.session(&cookie_value(request.header("cookie"), "fleet_owner"), device.map(|d| d.binding.as_str()))
    }

    /// Who holds this session, bound to `device` where one is known. Everything here is this computer's own, so a sign-in for
    /// one project has no right to it.
    fn session(&self, token: &str, device: Option<&str>) -> Result<Option<Person>, Unanswered> {
        if token.is_empty() { return Ok(None); }
        match device {
            Some(binding) => self.authority.signed_in_on(token, binding, Of::Computer),
            None => self.authority.signed_in(token, Of::Computer),
        }
    }

    fn unanswered<S: Read>(&self, request: &HttpRequest, body: &mut S) -> HttpResponse {
        drain_content_length(body, request, self.settings.max_request_bytes);
        let why = "The place that keeps your sign-in does not answer, so nobody is signed in here now. Try again in a moment.";
        if request.method == "POST" { HttpResponse::json(503, serde_json::json!({"error": why, "code": "sign_in_unanswered"})) } else { HttpResponse::plain(503, why) }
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
                if !door.allowed_peers.contains(&peer)
                    && !(self.has_visitors() && (request.target == link::COME || self.by_link(request).is_some()))
                    && (self.owner_device.is_none()
                        || (self.settings.owner_logins.is_empty() && !self.has_visitors())
                        || !match self.lookup_device(addr) {
                            Some(DeviceMatch::Verified(_)) => !self.settings.owner_logins.is_empty(),
                            Some(DeviceMatch::Listed(_)) => true,
                            _ => false,
                        })
                {
                    return false;
                }
                self.names_this_door(host, listener, serving_port)
            }
        }
    }

    /// Whether this Host is one of a tailnet door's own names; who the peer is is not asked.
    fn names_this_door(&self, host: &str, listener: ListenerKind, serving_port: u16) -> bool {
        let tls = listener == ListenerKind::TailnetTls;
        if tls && (!self.settings.tls || self.settings.tls_port == 0) { return false; }
        let Some(door) = &self.tailnet else { return false };
        let port = if tls { self.settings.tls_port } else { serving_port };
        let outside = tls && crate::listen::host_is_outside(host, self.tailnet_name(), self.settings.tls_outside_port);
        // On 443 a browser sends the Host without its port; on any other TLS port that stays refused.
        let host = if tls { crate::listen::tls_host(host, port) } else { host.into() };
        split_host(&host).is_some_and(|(name, _)| !is_loopback_name(&name)
            && (outside || host_allowed(&host, &door.bind_host, port) || host_is_name(&host, self.tailnet_name(), port)))
    }

    fn canonical_redirect(
        &self,
        request: &HttpRequest,
        listener: ListenerKind,
        peer: IpAddr,
        signed_in: bool,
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
        if !self.settings.host_name.is_empty() && (!is_navigation(request.header("sec-fetch-mode")) || signed_in) {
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
        let _ = self.board_cache.beside(self.live.op.as_ref(), self.settings.effective_ttl_s("seats", false));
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
    /// The head, then this many bytes of the file, never held whole.
    File(HttpResponse, std::fs::File, u64),
    Sse {
        /// The room asked for, and where in its agent's transcript the reader stands.
        of: (String, Option<u64>),
        head_only: bool,
        max_events: Option<usize>,
        /// A call reads it, and for as long as its window stands.
        call: Option<PostGate>,
    },
    Line(Box<shared::OpenLine>),
    Look(Box<agent_page::Look>),
}

/// How often the stream of a call asks whether its window still stands.
const CALL_ASKED_EVERY: Duration = Duration::from_millis(500);

/// How often an open lane looks whether its agent wrote, and so the most often that draws the page again. A look with
/// nothing new is one stat; the words waited for the look longer than for all the rest of their way.
const FOLLOW_EVERY: Duration = Duration::from_millis(500);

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
        for name in ["dms", "tab", "q", "unread", "all", "last", "full", "tome", "thread", "his"] {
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

/// `X-Fleet-Voice-Names` carries the room's agent names (and its project's name), each once,
/// plain characters only, at most 32: forwarded to the speech reader as a `names` form field so
/// a reader that knows names (Peel/Merge) hears them right. A reader that does not know the
/// field answers as before. Absent or over-long degrades to fewer names, never a refusal.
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
    // One name a line or with commas; each trimmed, plain characters only, each once, at most 32.
    let names = {
        let mut seen = std::collections::BTreeSet::new();
        request
            .header("x-fleet-voice-names")
            .unwrap_or("")
            .split(['\n', ','])
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.chars().all(|c| !c.is_control()))
            .filter(|n| seen.insert(n.to_ascii_lowercase()))
            .take(32)
            .map(str::to_owned)
            .collect::<Vec<String>>()
    };
    VoiceTurnMeta {
        body_ms: 0,
        preroll_ms: num("x-fleet-voice-preroll-ms"),
        speech_ms: num("x-fleet-voice-speech-ms"),
        silence_ms: num("x-fleet-voice-silence-ms"),
        end_reason: text("x-fleet-voice-end-reason", 32),
        page: text("x-fleet-page", 128),
        names,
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

pub(crate) fn write_http_response<S: Write>(
    stream: &mut S,
    response: HttpResponse,
    strict_door_headers: bool,
) -> io::Result<()> {
    // In one piece: on a connection that stays open a small last piece would wait for the browser's word on the one before.
    let mut whole = Vec::new();
    write_http_head(&mut whole, &response, response.body.len() as u64, strict_door_headers)?;
    if !response.head_only {
        whole.extend_from_slice(&response.body);
    }
    stream.write_all(&whole)?;
    stream.flush()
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

fn chat_data((status, data): (u16, Value)) -> PageData {
    let mut facts = data.as_object().cloned().unwrap_or_default();
    facts.insert("status".into(), Value::from(status));
    PageData { state: "ok".into(), sources: Vec::new(), facts }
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
            let (held, fresh) = match cache.lookup("seats", settings.seats_ttl_s) {
                // A last front's kept read is put in the cache at the start under a new fill time: "kept_at" says it is old.
                crate::cache::CacheLookup::Fresh(held, _) => { let fresh = !held.facts.contains_key("kept_at"); (Some(held), fresh) }
                crate::cache::CacheLookup::Stale { data, claim, .. } => {
                    if let Some(claim) = claim {
                        match refill { Some(spawn) => spawn(claim), None => cache.cancel_fill("seats", claim) }
                    }
                    (Some(data), false)
                }
                crate::cache::CacheLookup::Miss => (None, false),
            };
            let seats = held.or_else(|| (seat_walk.is_none() && store.root().join("seats").is_dir())
                .then(|| held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill)));
            if let Some(seats) = seats {
                crate::activity_page::overlay_live_seats(&mut data, &seats, fresh);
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
        "guards" => crate::estate_readers::read_guards(store, decisions, live.op.as_ref(), Some((&cache.census, settings.refresh_s as f64))),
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
            Some(quota) => {
                let mut data = crate::live::capacity_supply(store.read_page(quota, &Map::new()));
                // Only where it lists no account does the page ask what its agents use instead.
                if crate::home_work::no_account(&data.facts["supply"]) {
                    let seats = held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill);
                    data.facts.insert("own_servers".into(), crate::home_work::own_servers(&seats).into());
                }
                data
            }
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
            Some(chat) => chat_data(chat.read(arg, query, settings)),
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
    crate::roster::enrich_team_roles(&mut data, readiness_global);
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

pub(crate) use fleetd_infra::crypto::token_equal;

#[cfg(test)]
mod call_tests;

#[cfg(test)]
struct ReadOnly;
#[cfg(test)]
impl OwnerAuthority for ReadOnly {
    fn valid_owner_session(&self, _: &str) -> bool { false }
}
#[cfg(test)]
impl DomainWrite for ReadOnly {
    fn write(&self, _: &str, _: Value) -> Result<WriteOutcome, WriteError> { panic!("GET must not write") }
}

// danger: login: on a connection that stays open, words a request carries are answered as a request of their own
#[cfg(test)]
#[test]
fn what_a_request_carries_is_never_the_next_request() {
    struct Line(io::Cursor<Vec<u8>>, Vec<u8>);
    impl Read for Line { fn read(&mut self, to: &mut [u8]) -> io::Result<usize> { self.0.read(to) } }
    impl Write for Line {
        fn write(&mut self, said: &[u8]) -> io::Result<usize> { self.1.write(said) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let root = std::env::temp_dir().join(format!("g5-in-turn-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let console = Console::try_new(root.clone(), ConsoleSettings::default(), None, Arc::new(ReadOnly), Arc::new(ReadOnly)).unwrap();
    let port = console.settings.port;
    let more = format!("GET /health?format=json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    let left = |ahead: &str, first: &str, lines: &str| {
        let mut line = Line(io::Cursor::new(format!("{first} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{lines}\r\n{more}")[ahead.len()..].into()), Vec::new());
        let left = console.serve_peer(&mut line, Some(ahead.into()), ([127, 0, 0, 1], 9).into(), ListenerKind::Loopback, &AtomicBool::new(false), port).unwrap();
        let said = String::from_utf8_lossy(&line.1).into_owned();
        assert_eq!((said.matches("HTTP/1.1 ").count(), said.contains("\r\nConnection: close\r\n")), (1, left.is_none()), "{first} {lines}: {said}");
        left
    };
    let page = "GET /console_box.js";
    for ahead in ["", "GET /cons"] { assert_eq!(left(ahead, page, "Connection: keep-alive\r\n").as_deref(), Some(more.as_bytes())); }
    let body = format!("Content-Length: {}\r\n", more.len());
    for (first, lines) in [(page, body.as_str()), (page, "Content-Length : 9\r\n"), (page, "Transfer-Encoding: chunked\r\n"), (page, "Transfer-Encoding:\r\n chunked\r\n"), (page, "Upgrade: h2c\r\n"),
        (page, "Connection: close\r\n"), ("POST /api/owner/chat", body.as_str()), ("POST /api/owner/chat", ""), ("HEAD /console_box.js", ""), ("GET /nothing", "")] {
        assert_eq!(left("", first, lines), None, "{first} {lines}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
#[test]
fn tailnet_host_port_tracks_the_serving_transport() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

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
