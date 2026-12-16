//! Bounded HTTP/1.1 console surface, SSE sensor stream, fragment parts, and write admission.
//!
//! Enforces `console.max_connections` (503), `console.max_header_bytes` (431),
//! `Transfer-Encoding` refusal, loopback + tailnet admission, exact Gen3 `write_refusal` order,
//! RAII post-write cache invalidation, `/sensors?stream=1` SSE, and `/signing?part=receipts`.

use crate::backing::{BackingStore, PageData, ReadLimits};
use crate::chat::{ChatPage, UnreadCache, UnreadSummary};
use crate::decisions::DecisionStore;
use crate::cache::{
    over_budget, page_weight, CacheLookup, FillPool, PageCache, PageMetrics, PostWriteInvalidator,
};
use crate::health::FrontHealth;
use crate::listen::{
    host_allowed, host_is_name, is_local_name, is_navigation, host_printable, is_loopback_name, is_loopback_peer, normalize_ip, split_host,
    validate_tailnet_door, ConnectionLimiter, ListenerKind, TailnetDoor,
};
use crate::registry::{page_by_key, Page, ACTUATOR_ROUTES, EXPERT_ROUTES, MODEL_ROUTES};
use crate::render::{
    make_read_only, render_html, render_html_with_meta, render_json_envelope, render_part_html,
    shipped_js, RenderOptions, ShellMeta, Stamp,
};
use crate::settings::ConsoleSettings;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const WALK_HEADER: &str = "x-fleet-walk";
pub const GAUGE_HEADER: &str = "x-fleet-gauge";

pub trait OwnerAuthority: Send + Sync {
    /// Whether the `fleet_owner` cookie's token is a live owner session. There is no
    /// implicit or default identity; an absent or invalid token is always `false`.
    fn valid_owner_session(&self, token: &str) -> bool;
    /// The owner door's own origin, where every write a page offers opens (gen3 `console.door_url`,
    /// fleetd/console.py:580-585); `None` while no door serves.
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
    child_census: Option<Arc<dyn crate::seat_walk::ChildCensus>>,
    roster_sources: Option<Arc<crate::seat_walk::RosterSources>>,
    live: crate::live::LiveSources,
    board_cache: crate::live::BoardCache,
    gen5: Arc<crate::gen5_board::Gen5Board>,
    unread_cache: Mutex<UnreadCache>,
}

/// Duty 14's slice record (gen3 learn_actuator.py:285 `slice_view`), bound by the front's composition: `(newest) -> record`.
pub type SliceRead = Arc<dyn Fn(usize) -> Value + Send + Sync>;

/// Page-specific styles and stripped inline scripts (comment lines and indentation omitted, matching gen3 `shipped_js`).
const CHAT_STYLE: &str = include_str!("../assets/console_chat.css");
const HOME_STYLE: &str = include_str!("../assets/console_homegrid.css");
const HOMEGRID_CSS: &[u8] = include_bytes!("../assets/console_homegrid.css");
const HOMEGRID_JS: &[u8] = include_bytes!("../assets/console_homegrid.js");
static SHELL_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js")]));
static CHAT_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_chat.js")]));
static DECIDE_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_decide.js")]));
static HOME_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_homegrid.js")]));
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
        let gen5 = Arc::new(crate::gen5_board::Gen5Board::new(crate::gen5_board::Gen5Sources::live(&state_root), true));
        Ok(Self {
            state_root, settings, write_token: token, tailnet, tailnet_name: String::new(), lan_bind: None, store, cache, fills, metrics,
            limiter: ConnectionLimiter::new(), authority, writer,
            chat: None, decisions: None, front_health: None, slice: None, seat_walk: None,
            tasks: None, child_census: None, roster_sources: None,
            live: crate::live::LiveSources::default(), board_cache: crate::live::BoardCache::default(), gen5, unread_cache: Mutex::new(UnreadCache::default()),
        })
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

    /// Bind duty 14's slice record to the Slice page (gen3 console_pages.py:1401 `slice_read`).
    pub fn with_slice(mut self, slice: SliceRead) -> Self {
        self.slice = Some(slice);
        self
    }
    /// Bind the walk that states each seat on the seat-record pages (live: [`crate::seat_walk::LiveWalk`]).
    pub fn with_seat_walk(mut self, walk: Arc<dyn crate::seat_walk::SeatWalk>) -> Self {
        self.seat_walk = Some(walk);
        self
    }

    /// Bind duty 8's open task rows to the Work page and Home's Work tile (gen3 `_tasks` over the task handler).
    pub fn with_tasks(mut self, tasks: crate::home_work::TaskRows) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// Bind duty 8's resident `follow.jsonl` fold (goals + open rows) so `/big-asks`, `/plan`, and `/work` fallback
    /// read from the one warm task fold instead of re-streaming `follow.jsonl` from disk.
    pub fn with_follow_rows(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.store = self.store.with_follow_rows(rows);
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

    /// A page's data: live Chat, Health, Home, Work, Slice, Seats, Team, Roster, and bound resident readers, every other page from backing reads.
    fn read_data(&self, page: &Page, arg: &str, query: &Map<String, Value>) -> PageData {
        read_page_data(
            &self.store, &self.settings,
            self.chat.as_deref(), self.decisions.as_deref(),
            self.front_health.as_deref(), &self.metrics,
            self.seat_walk.as_deref(), self.slice.as_ref(), self.tasks.as_ref(),
            self.child_census.as_deref(), self.roster_sources.as_deref(), &self.live, &self.gen5,
            page, arg, query,
        )
    }

    /// `fleet seat check <seat>`'s reader (gen3 `fleetd/seats/doctor.py` `check_reading` -> `console_roster.seat_check`):
    /// the `/roster` page's own [`Self::read_data`] for the one seat — the same records walk, enrichment and sensors the
    /// page draws — narrowed to `{"state","seat","row","dots","green","bad"}` by [`crate::roster::seat_check_doc`], so
    /// the CLI verb and the page cannot disagree. Bound into duty 2's seats duty by the front (fleetd-console depends on
    /// fleetd-seats, never the reverse).
    pub fn seat_check(&self, seat: &str) -> serde_json::Value {
        let Some(page) = page_by_key("roster") else {
            return serde_json::json!({"state": "unknown", "why": "the roster page is not registered"});
        };
        let data = self.read_data(page, "", &Map::new());
        crate::roster::seat_check_doc(&data, seat)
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
        self.gen5 = Arc::new(crate::gen5_board::Gen5Board::new(crate::gen5_board::Gen5Sources::live(&global), true));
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
                    self.dispatch(&head, &mut body_stream, peer, listener)
                };
                match outcome {
                    Dispatch::Response(resp) => write_http_response(stream, resp, false),
                    Dispatch::Sse {
                        seat,
                        head_only,
                        max_events,
                    } => self.serve_sse(stream, &seat, head_only, max_events),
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
        peer: IpAddr,
        listener: ListenerKind,
    ) -> Dispatch {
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
        if !self.admitted(peer, listener, &request) {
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
        if request.method == "POST" {
            if listener == ListenerKind::Loopback
                && self.settings.write_routes.contains(&target.path)
            {
                return Dispatch::Response(self.answer_write(
                    &target.path,
                    &request,
                    body_stream,
                    peer,
                ));
            }
            drain_content_length(body_stream, &request, self.settings.max_request_bytes);
            return Dispatch::Response(method_not_allowed_405());
        }
        if request.method != "GET" && request.method != "HEAD" {
            return Dispatch::Response(method_not_allowed_405());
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
        self.answer_page(&target, &request, peer, listener)
    }

    fn answer_page(
        &self,
        target: &Target,
        request: &HttpRequest,
        peer: IpAddr,
        listener: ListenerKind,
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
        if target.path == "/console_homegrid.js" {
            return Dispatch::Response(HttpResponse {
                status: 200,
                content_type: "text/javascript; charset=utf-8".into(),
                body: HOMEGRID_JS.to_vec(),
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
        let first = target.path.trim_start_matches('/').split('/').next().unwrap_or("");
        let key = if first.is_empty() { "home" } else { first };
        // /gen5 is no PAGES row: it answers only while its host file names the board's sources (crate::gen5_board).
        let page = match page_by_key(key) {
            Some(page) => page,
            None if key == crate::gen5_board::PAGE.key && self.gen5.enabled() => &crate::gen5_board::PAGE,
            None => return Dispatch::Response(HttpResponse::plain(404, "no such page")),
        };
        let arg = target
            .path
            .trim_start_matches('/')
            .split_once('/')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
        if page.supports_stream
            && target.query.get("stream").and_then(Value::as_str) == Some("1")
        {
            let max_events = target
                .query
                .get("max_events")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok());
            return Dispatch::Sse {
                seat: arg,
                head_only: request.method == "HEAD",
                max_events,
            };
        }

        let gauge = listener == ListenerKind::Loopback
            && is_loopback_peer(peer)
            && request.header(GAUGE_HEADER) == Some("1");
        let began = Instant::now();
        let owner_ok = self.owner_can_act(
            listener,
            peer,
            &cookie_value(request.header("cookie"), "fleet_owner"),
        );
        let read_only = listener == ListenerKind::Tailnet || !owner_ok;
        let is_json = target.query.get("format").and_then(Value::as_str) == Some("json");

        // Handle `?part=<name>` (e.g. `/signing?part=receipts`), always fresh & uncached.
        if let Some(part) = target.query.get("part").and_then(Value::as_str) {
            if page.parts.contains(&part) {
                let mut data = self.read_part(page, part);
                if read_only {
                    make_read_only(&mut data);
                }
                let spent_ms = began.elapsed().as_secs_f64() * 1000.0;
                self.metrics.note_page_wall(
                    &format!("{}.{part}", page.key),
                    spent_ms,
                    Some(0.0),
                    gauge,
                );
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
        // The page hold is filled only by an HTML draw, so an agent's JSON read never stands in for the owner's page. A
        // JSON read may serve a held answer, except the Chat page's, which is the verb and always reads fresh (gen3
        // console_pages.py `_chat_key` is None for ?format=json).
        let held = ttl_s > 0.0 && !(is_json && page.key == "chat");
        let built_at = UtcTimestamp::now();
        let (mut data, mut gen, read_at, from_hold) = if held {
            // A new install's first visit: the read kept since the start found no seats, and the seats came after it.
            let looked = if !gauge && self.cache.holds_nothing(&cache_key) { CacheLookup::Miss } else { self.cache.lookup(&cache_key, ttl_s) };
            match looked {
                CacheLookup::Fresh(cached, gen) => {
                    let at = self.cache.read_at(&cache_key);
                    (cached, gen, at, true)
                }
                CacheLookup::Stale { data: cached, generation, claim } => {
                    let at = self.cache.read_at(&cache_key);
                    if let Some(claim) = claim {
                        self.spawn_background_fill(page, cache_key, claim, arg.clone(), target.query.clone());
                    }
                    (cached, generation, at, true)
                }
                CacheLookup::Miss => {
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
            data = enrich(data, &self.live, &self.board_cache, self.settings.seats_ttl_s);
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
            // The write controls are about THIS request, never the held data (gen3 `_chat_controls`).
            if data.facts.get("room").is_some_and(Value::is_object) {
                chat.controls(&mut data.facts, &self.settings);
            }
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
        let effective_adv = if !cross_nav && matches!(query_adv, Some("0" | "1")) {
            let val = query_adv.unwrap_or("0");
            extra_headers.push_str(&format!(
                "Set-Cookie: advanced={val}; Path=/; SameSite=Strict; HttpOnly\r\n"
            ));
            val == "1"
        } else if cookie_adv == "1" || cookie_adv == "0" {
            cookie_adv == "1"
        } else {
            self.settings.user_mode == "engineer"
        };

        let token = if owner_ok
            && listener == ListenerKind::Loopback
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
        let main = if chat_page {
            Some(crate::chat::draw(&Value::Object(data.facts.clone())))
        } else if on_you_page {
            Some(crate::decisions::draw_on_you(&data))
        } else if page.key == "health" {
            Some(crate::health::draw(&data))
        } else if page.key == crate::gen5_board::PAGE.key {
            Some(crate::gen5_board::draw(&data))
        } else if page.key == "home" {
            let door = (!read_only && listener == ListenerKind::Loopback).then(|| self.authority.door_url()).flatten();
            Some(crate::home_work::draw_home(&data, door.as_deref()))
        } else {
            let door = (!read_only && listener == ListenerKind::Loopback)
                .then(|| self.authority.door_url())
                .flatten();
            crate::pages_b1::draw(page, &data, &target.query, page_write, door.as_deref())
                .or_else(|| crate::render::draw_view(page.key, &data, door.as_deref(), &target.query))
        };
        let room = chat_page && data.facts.get("room").is_some_and(Value::is_object);
        let script = if room { CHAT_SCRIPT.as_str() }
            else if on_you_page && !read_only && token.is_some() { DECIDE_SCRIPT.as_str() }
            else if page.key == "actuators" && can_act { ACTUATORS_SCRIPT.as_str() }
            else if page.key == "experts" && can_exp { EXPERTS_SCRIPT.as_str() }
            else if page.key == "models" && can_mod { MODELS_SCRIPT.as_str() }
            else if page.key == "home" { HOME_SCRIPT.as_str() }
            else if !page.parts.is_empty() { PARTS_SCRIPT.as_str() }
            else { SHELL_SCRIPT.as_str() };
        let style = if room { CHAT_STYLE } else if page.key == "home" { HOME_STYLE } else { "" };
        let unread = self.chat.as_deref().map(|c| c.unread_summary(&self.settings, &self.unread_cache));
        let chat_badge = unread.as_ref().and_then(UnreadSummary::badge);
        let mentions = unread.as_ref().map_or(0, |u| u.mentions);
        let beacon = (unread.as_ref().map_or(0, |u| u.unread as u64), mentions as u64);
        let badge_pair = chat_badge.as_deref().map(|b| [("chat", b)]);
        let render_opts = RenderOptions {
            // gen3 `_shell`: write tokens go only with pages whose write route is admitted.
            write_token: if (chat_page && !room) || (matches!(page.key, "actuators" | "experts" | "models") && !page_write) { None } else { token },
            advanced: effective_adv, read_only, main: main.as_deref(), style, script,
            reading_only_notice: listener == ListenerKind::Loopback && !owner_ok, beacon,
        };
        let html = if read_at.is_none() && chat_badge.is_none() && mentions == 0 {
            render_html(page, &data, &self.settings, render_opts)
        } else {
            let meta = ShellMeta {
                stamp: Some(Stamp::from_page_data(&data, read_at, built_at)),
                beacon: chat_badge.as_deref(), mentions,
                badges: badge_pair.as_ref().map_or(&[], |pair| pair.as_slice()),
            };
            render_html_with_meta(page, &data, &self.settings, render_opts, meta)
        };
        let weight = page_weight(&html);
        self.metrics.record_overweight(page.key, over_budget(&self.settings.budgets, page.key, &weight));
        self.metrics.note_page_wall(page.key, began.elapsed().as_secs_f64() * 1000.0, Some(0.0), gauge);
        Dispatch::Response(HttpResponse {
            status, content_type: "text/html; charset=utf-8".into(),
            body: html.into_bytes(), extra_headers, head_only: request.method == "HEAD",
        })
    }

    fn spawn_background_fill(&self, page: &'static Page, cache_key: String, claim: u64, arg: String, query: Map<String, Value>) {
        let (store, settings) = (self.store.clone(), self.settings.clone());
        let (chat, decisions, front_health) = (self.chat.clone(), self.decisions.clone(), self.front_health.clone());
        let (metrics, seat_walk, slice, tasks) = (Arc::clone(&self.metrics), self.seat_walk.clone(), self.slice.clone(), self.tasks.clone());
        let (child_census, roster_sources, live, gen5) = (self.child_census.clone(), self.roster_sources.clone(), self.live.clone(), Arc::clone(&self.gen5));
        let (cache, cancel_key) = (Arc::clone(&self.cache), cache_key.clone());
        let submitted = self.fills.submit(Box::new(move || {
            let mut guard = FillClaimGuard { cache: Arc::clone(&cache), key: cache_key.clone(), claim, armed: true };
            let fresh = read_page_data(
                &store, &settings, chat.as_deref(), decisions.as_deref(),
                front_health.as_deref(), &metrics, seat_walk.as_deref(), slice.as_ref(), tasks.as_ref(),
                child_census.as_deref(), roster_sources.as_deref(), &live, &gen5,
                page, &arg, &query,
            );
            cache.finish_fill(cache_key, claim, fresh);
            guard.armed = false;
        }));
        if !submitted { self.cache.cancel_fill(&cancel_key, claim); }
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
        seat: &str,
        head_only: bool,
        max_events: Option<usize>,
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
        let Some(mut gen) = self.store.sensors_generation(seat) else {
            stream.write_all(b"event: gone\ndata: no such seat\n\n")?;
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
        while Instant::now() < deadline {
            thread::sleep(poll);
            match self.store.sensors_generation(seat) {
                None => {
                    let _ = stream.write_all(b"event: gone\ndata: no such seat\n\n");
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

    fn answer_write<S: Read>(
        &self,
        path: &str,
        request: &HttpRequest,
        body_stream: &mut S,
        peer: IpAddr,
    ) -> HttpResponse {
        // Exact Gen3 write_refusal check BEFORE parsing body (`fleetd/console.py:1357`),
        // draining bounded Content-Length first so TCP close sends FIN rather than RST.
        if let Some(why) = self.write_refusal(request, peer) {
            drain_content_length(body_stream, request, self.settings.max_request_bytes);
            return HttpResponse::json(
                403,
                serde_json::json!({"error": why, "code": "not_the_owners_page"}),
            );
        }
        let size = match request
            .header("content-length")
            .and_then(|x| x.parse::<usize>().ok())
        {
            Some(size) if size <= self.settings.max_request_bytes => size,
            _ => {
                return HttpResponse::plain(
                    413,
                    "the body is required, and at most console.max_request_bytes",
                )
            }
        };
        let mut body = vec![0u8; size];
        if size > 0 && body_stream.read_exact(&mut body).is_err() {
            return HttpResponse::plain(
                413,
                "the body is required, and at most console.max_request_bytes",
            );
        }
        let payload = if body.is_empty() {
            Value::Object(Map::new())
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(payload) => payload,
                Err(_) => {
                    return HttpResponse::json(400, serde_json::json!({"error": "the body is JSON"}))
                }
            }
        };
        if !payload.is_object() {
            return HttpResponse::json(
                400,
                serde_json::json!({"error": "the body is a JSON object"}),
            );
        }
        // RAII Drop guard guarantees cache invalidation even if writer errors or panics.
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
        if let (Some(chat), Some(fields)) = (&self.chat, payload.as_object()) {
            let answered = match path {
                "/api/owner/chat" => Some(chat.post(fields)),
                "/api/owner/chat/read" => Some(chat.mark_read(fields)),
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

    /// Exact Gen3 `Console.write_refusal` check order (`fleetd/console.py:1297-1320`):
    /// 1. loopback peer
    /// 2. loopback Host with matching port
    /// 3. Origin == http://<host>:<port>
    /// 4. Sec-Fetch-Site == same-origin
    /// 5. Content-Type == application/json
    /// 6. valid `fleet_owner` session cookie
    /// 7. constant-time `X-Fleet-Page` == `write_token`
    pub fn write_refusal(&self, request: &HttpRequest, peer: IpAddr) -> Option<&'static str> {
        if !is_loopback_peer(peer) {
            return Some(
                "a write is made from a loopback socket on your laptop; non-loopback peers may not write",
            );
        }
        let Some(host) = request.header("host") else {
            return Some(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        };
        let Some((name, Some(port))) = split_host(host) else {
            return Some(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        };
        if port != self.settings.port || !is_local_name(&name, &self.settings.host_name) {
            return Some(
                "a write is made on your laptop's console (a loopback Host); the phone's listener answers no write",
            );
        }
        let expected_origin = format!("http://{}:{}", host_printable(&name), self.settings.port);
        if request.header("origin").map(str::to_ascii_lowercase) != Some(expected_origin) {
            return Some("a write comes from this console's own page (its Origin)");
        }
        if request.header("sec-fetch-site") != Some("same-origin") {
            return Some("a write comes from this console's own page (Sec-Fetch-Site)");
        }
        if request
            .header("content-type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .map(|v| v.eq_ignore_ascii_case("application/json"))
            != Some(true)
        {
            return Some("a write is a JSON body from the page's own script");
        }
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

    fn admitted(&self, peer: IpAddr, listener: ListenerKind, request: &HttpRequest) -> bool {
        let Some(host) = request.header("host") else {
            return false;
        };
        match listener {
            ListenerKind::Loopback => {
                is_loopback_peer(peer)
                    && (host_allowed(host, &self.settings.bind_host, self.settings.port)
                        || host_is_name(host, &self.settings.host_name, self.settings.port))
            }
            ListenerKind::Lan => {
                !self.settings.lan_name.is_empty() && crate::listen::is_lan_ip(peer)
                    && (host_is_name(host, &self.settings.lan_name, self.settings.port)
                        || self.lan_bind.is_some_and(|ip| host_allowed(host, &ip.to_string(), self.settings.port)))
            }
            ListenerKind::Tailnet => {
                let Some(door) = &self.tailnet else {
                    return false;
                };
                let norm_peer = normalize_ip(peer);
                if !door.allowed_peers.contains(&norm_peer) {
                    return false;
                }
                let Some((name, _)) = split_host(host) else {
                    return false;
                };
                !is_loopback_name(&name)
                    && (host_allowed(host, &door.bind_host, self.settings.port)
                        || host_is_name(host, &self.tailnet_name, self.settings.port))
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
        let (store, seat_walk, cache) = (self.store.clone(), self.seat_walk.clone(), Arc::clone(&self.cache));
        let (child_census, roster_sources) = (self.child_census.clone(), self.roster_sources.clone());
        let _ = self.fills.submit(Box::new(move || {
            let (mut fresh, census) = store.read_seats_with_walk(seat_walk.as_deref());
            crate::roster::enrich_team(&mut fresh, census.as_ref(), child_census.as_deref(), roster_sources.as_ref().map(|r| r.chat_dir.as_path()), roster_sources.as_ref().map(|r| r.global_dir.as_path()));
            crate::roster::enrich_mood(&mut fresh, store.root(), &store.global_dir());
            let _ = cache.put("seats".into(), fresh);
        }));
    }
}

enum Dispatch {
    Response(HttpResponse),
    Sse {
        seat: String,
        head_only: bool,
        max_events: Option<usize>,
    },
}

fn page_cache_key(page: &Page, arg: &str, query: &Map<String, Value>) -> String {
    if page.source == crate::registry::SourceKind::SeatRecords {
        return "seats".to_owned();
    }
    if page.key == "chat" {
        // gen3 console_pages.py `_chat_key`: one held answer per view, a room or lane and every query that shapes it.
        let mut parts = vec![arg.to_owned()];
        for name in ["dms", "q", "unread", "all", "last", "full"] {
            match query.get(name).and_then(Value::as_str) {
                Some(v) if !v.is_empty() => parts.push(format!("{name}={v}")),
                _ => {}
            }
        }
        return format!("chat:{}", parts.join("&"));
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
    if arg.is_empty() {
        page.key.to_owned()
    } else {
        format!("{}:{arg}", page.key)
    }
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
        ListenerKind::Tailnet => {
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
        let got = stream.read(&mut chunk[..want])?;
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

#[allow(clippy::too_many_arguments)]
fn read_page_data(
    store: &BackingStore, settings: &ConsoleSettings,
    chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, front_health: Option<&dyn FrontHealth>,
    metrics: &PageMetrics, seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    slice: Option<&SliceRead>, tasks: Option<&crate::home_work::TaskRows>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>, roster_sources: Option<&crate::seat_walk::RosterSources>,
    live: &crate::live::LiveSources, gen5: &crate::gen5_board::Gen5Board,
    page: &Page, arg: &str, query: &Map<String, Value>,
) -> PageData {
    match page.key {
        "gen5" => {
            let seats = store.read_seats_stated(seat_walk);
            gen5.read_with_seats(&crate::health::read(front_health, metrics, settings), live.op.as_ref(), Some(&seats))
        }
        "home" => crate::home_work::read_home(store, settings, chat, decisions, seat_walk, tasks, live),
        "work" => crate::live::read("work", live, settings, query)
            .unwrap_or_else(|| crate::home_work::read_work(tasks, settings)),
        "projects" => crate::projects::read(store, settings, tasks, live, page, arg, query),
        "signing" => crate::live::signing(store.read_signing(), live),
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
        "health" => crate::health::read(front_health, metrics, settings),
        "slice" => match slice {
            Some(read) => crate::backing::slice_page(read(settings.slice_turns_shown)),
            None => store.read_page(page, arg, query),
        },
        "roster" => {
            let (mut data, census) = store.read_seats_with_walk(seat_walk);
            if let Some(rs) = roster_sources {
                crate::roster::enrich_roster(&mut data, store.root(), rs, census.as_ref(), child_census);
            }
            data
        }
        _ if page.source == crate::registry::SourceKind::SeatRecords => {
            let (mut data, census) = store.read_seats_with_walk(seat_walk);
            crate::roster::enrich_team(&mut data, census.as_ref(), child_census, roster_sources.map(|r| r.chat_dir.as_path()), roster_sources.map(|r| r.global_dir.as_path()));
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
            data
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
        key => crate::live::read(key, live, settings, query).unwrap_or_else(|| store.read_page(page, arg, query)),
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
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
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
