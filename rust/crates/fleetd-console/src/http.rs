//! Bounded HTTP/1.1 console surface, SSE room stream, fragment parts, and write admission.

use crate::backing::{BackingStore, PageData, ReadLimits};
use crate::chat::{ChatPage, UnreadCache, UnreadSummary, VoiceTurnMeta};
use crate::decisions::DecisionStore;
use crate::cache::{
    over_budget, page_weight, CacheLookup, ColdLookup, FillPool, Held, PageCache, PageMetrics, PostWriteInvalidator,
};
use crate::health::FrontHealth;
use crate::listen::{
    host_allowed, host_is_name, is_local_name, is_navigation, host_printable, is_loopback_name, is_loopback_peer, normalize_ip, split_host,
    validate_tailnet_door, ConnectionLimiter, ListenerKind, TailnetDoor,
};
use post::{CHAT_IMAGE_PATH, VOICE_CALL_PATH, VOICE_EOT_PATH, VOICE_STT_PATH, VOICE_TTS_PATH, VOICE_WARM_PATH};
use crate::registry::{post, page_by_key, Page, ACTUATOR_ROUTES, CHAT_ROUTES, EXPERT_ROUTES, MODEL_ROUTES};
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
mod page_answer;
mod page_data;
mod setters;
use page_data::*;
pub use page_data::read_seats_unified;
pub(crate) use page_data::project_health_ops_records;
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
const DRAWN_WITHIN_MULTIPLIER: f64 = 2.0;

const DOTS_READ_MAX_LOOKS: f64 = 2.0;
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
            live: crate::live::LiveSources::default(), board_cache: crate::live::BoardCache::default(), unread_cache: Arc::default(), card_bookings: Default::default(),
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

    /// False whenever the answer is not known to be about this very device: then ntfy goes on.
    fn is_phone(&self, addr: SocketAddr, device: &OwnerDevice) -> bool {
        let peer = SocketAddr::new(normalize_ip(addr.ip()), addr.port());
        self.device_os.as_ref().and_then(|os| os(peer))
            .is_some_and(|(id, os)| device.binding.rsplit_once('/').is_some_and(|(_, own)| own == id) && crate::push::phone_os(&os))
    }

    pub fn settings(&self) -> &ConsoleSettings {
        &self.settings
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
            None if self.settings.tls_cert.is_empty() => "this computer has no certificate set up",
            None if !self.settings.tls || self.settings.tls_port == 0 => "it is not switched on for this computer",
            None => "this computer's tailnet name is not known",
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

    fn page_opens_path(&self) -> PathBuf { self.store.global_path(".state/console-page-opens.json") }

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

    fn write_payload<S: Read>(&self, request: &HttpRequest, stream: &mut S) -> Result<Value, HttpResponse> {
        let refuse = |status, why: String| HttpResponse::json(status, serde_json::json!({"error": why}));
        let most = self.settings.max_request_bytes;
        let size = request.header("content-length").and_then(|x| x.parse::<usize>().ok()).ok_or_else(|| refuse(400, "a write says how long it is".into()))?;
        if size > most {
            // Read to its end, or the browser sees a broken line in place of the answer.
            let _ = io::copy(&mut stream.take(size.min(16 * most) as u64), &mut io::sink());
            return Err(refuse(413, format!("This is too long to send at once: {} KB, and at most {} KB go. Send it in parts.", size.div_ceil(1024), most / 1024)));
        }
        if size == 0 { return Ok(Value::Object(Map::new())); }
        let mut body = vec![0u8; size];
        stream.read_exact(&mut body).map_err(|_| refuse(408, "Not all of it arrived, so nothing was saved. Send it again.".into()))?;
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
