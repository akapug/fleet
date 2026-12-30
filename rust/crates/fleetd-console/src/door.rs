//! Owns:
//! - `/auth` one-use bootstrap exchange (`?token=`) and authenticated handoff (`?once=`),
//! - bounded FIFO session and handoff tables (`owner_web.max_sessions`, `session_ttl_s`, `handoff_ttl_s`),
//! - all 18 GET `/api/*` endpoints and all 53 POST endpoints with per-route shape validation,
//! - `503 Outcome UNKNOWN` on ambiguous/timeout/unbound write outcomes,
//! - durable `owner-writes.jsonl` receipts written under `fleetd_infra::fs::LockGuard` with
//!   `fleetd_infra::time::UtcTimestamp` and strict secret redaction (no secret/config echo).

use crate::door_pages::SIGN_OUT_PAGE;
use crate::http::{
    cookie_value, is_doubled_header, parse_request, read_http_head, token_equal, url_decode,
    write_http_response, HeadRead, HttpRequest, HttpResponse, OwnerAuthority,
};
use crate::listen::{host_printable, is_loopback_peer};
use crate::registry::{KNOWN_GET_API_ENDPOINTS, KNOWN_POST_ENDPOINTS};
use crate::sessions::SessionStore;
use crate::settings::OwnerDoorSettings;
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LOOPBACK_NAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
const LOOPBACK_ONLY: &str = "the owner's door answers on loopback only";


const SESSION_COOKIE: &str = "fleet_owner";

/// Result of executing one owner-door domain read or write.
#[derive(Clone, Debug)]
pub enum BackendOutcome {
    /// Confirmed success with a JSON object payload.
    Ok(Value),
    /// Confirmed refusal (nothing mutated, HTTP 400).
    Refused(String),
    /// State conflict (e.g. stale_rev, withdrawn, dismissed -> HTTP 409).
    Conflict(Value),
    /// Unknown route (nothing mutated, HTTP 404).
    NotFound(String),
    /// Ambiguous outcome (timeout, writer failure, or unbound domain -> HTTP 503 Outcome UNKNOWN).
    Unknown(String),
}

/// Domain seam backing the Owner Door's 19 GET `/api/*` reads and 50 domain POST writes.
pub trait OwnerDoorBackend: Send + Sync {
    fn read_api(&self, path: &str, param: &str) -> Result<Value, (u16, String)>;
    fn write_api(&self, path: &str, payload: Value) -> BackendOutcome;
}

/// Durable receipt record appended to `<state_root>/run/owner-writes.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteReceipt {
    pub id: String,
    pub ts: String,
    pub route: String,
    pub status: u16,
    pub outcome: String,
    pub said: Vec<String>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

struct AuthTables {
    handoffs: VecDeque<(String, Instant)>,
    bootstrap_token: String,
    bootstrap_until: Instant,
    published: bool,
}

/// Stateful Owner Door server and `OwnerAuthority` implementation.
pub struct OwnerDoor {
    settings: OwnerDoorSettings,
    bearer: String,
    auth: Arc<Mutex<AuthTables>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    sessions: SessionStore,
    backend: Arc<dyn OwnerDoorBackend>,
}

impl OwnerDoor {
    pub fn new(
        settings: OwnerDoorSettings,
        backend: Arc<dyn OwnerDoorBackend>,
    ) -> io::Result<Self> {
        let door = Self::new_unpublished(settings, backend)?;
        door.publish_discovery()?;
        Ok(door)
    }

    /// Construct an `OwnerDoor` without publishing CLI discovery files (`run/ownerweb.json`,
    /// `run/ownerweb.token`) or starting the rotation thread yet. Callers that bind HTTP
    /// listeners separately should call [`Self::publish_discovery`] only after listeners are
    /// bound and ready to accept.
    pub fn new_unpublished(
        settings: OwnerDoorSettings,
        backend: Arc<dyn OwnerDoorBackend>,
    ) -> io::Result<Self> {
        if !settings.host_name.is_empty() {
            crate::listen::validate_name("console.host_name", &settings.host_name, crate::listen::HOST_NAME_SUFFIX)
                .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        }
        let bearer = token_urlsafe()?;
        let bootstrap_token = token_urlsafe()?;
        let exchange_ttl = fleetd_infra::time::safe_duration_secs(settings.exchange_ttl_s.max(1) as f64);
        let auth = Arc::new(Mutex::new(AuthTables {
            handoffs: VecDeque::new(),
            bootstrap_token,
            bootstrap_until: Instant::now() + exchange_ttl,
            published: false,
        }));
        let sessions = SessionStore::open(&settings.state_root, settings.session_ttl_s, settings.max_sessions)
            .with_bound_ttl(settings.device_ttl_s);
        Ok(Self {
            settings,
            bearer,
            auth,
            stop: Arc::new((Mutex::new(false), Condvar::new())),
            sessions,
            backend,
        })
    }

    /// Publish the private CLI discovery files once (`run/ownerweb.json` + `run/ownerweb.token`),
    /// then keep them fresh on exchange-token rotation. A door with no state root publishes nothing.
    pub fn publish_discovery(&self) -> io::Result<()> {
        if !self.settings.state_root.as_os_str().is_empty() {
            self.publish_bootstrap()?;
            self.lock_auth().published = true;
            self.spawn_bootstrap_refresh();
        }
        Ok(())
    }

    pub fn settings(&self) -> &OwnerDoorSettings {
        &self.settings
    }

    pub fn bearer(&self) -> &str {
        &self.bearer
    }

    pub fn bootstrap_token(&self) -> String {
        let mut tables = self.lock_auth();
        if tables.bootstrap_until <= Instant::now() {
            self.rotate_bootstrap_locked(&mut tables);
        }
        tables.bootstrap_token.clone()
    }

    pub fn stop(&self) {
        let (lock, cvar) = &*self.stop;
        *lock_unpoison(lock) = true;
        cvar.notify_all();
        let mut tables = self.lock_auth();
        tables.published = false;
        tables.handoffs.clear();
    }

    fn spawn_bootstrap_refresh(&self) {
        let (auth, stop, settings) = (Arc::clone(&self.auth), Arc::clone(&self.stop), self.settings.clone());
        thread::spawn(move || loop {
            let wait = {
                let tables = lock_unpoison(&auth);
                if !tables.published { break; }
                tables.bootstrap_until.saturating_duration_since(Instant::now())
            };
            let (lock, cvar) = &*stop;
            let guard = lock_unpoison(lock);
            if *guard { break; }
            let (guard, _) = cvar
                .wait_timeout_while(guard, wait.max(Duration::from_secs(1)), |stopped| !*stopped)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *guard { break; }
            drop(guard);
            let mut tables = lock_unpoison(&auth);
            if !tables.published { break; }
            if tables.bootstrap_until <= Instant::now() {
                fleetd_infra::dutyio::fold("console-door-bootstrap", || rotate_tables(&settings, &mut tables));
            }
        });
    }

    fn rotate_bootstrap_locked(&self, tables: &mut AuthTables) {
        rotate_tables(&self.settings, tables);
    }

    fn publish_bootstrap(&self) -> io::Result<()> {
        let tables = self.lock_auth();
        publish_with_settings(&self.settings, &tables.bootstrap_token)
    }

    /// Mint a new owner session bounded by `owner_web.max_sessions` and `session_ttl_s`, saved so a front restart keeps
    /// it (sessions.rs). A session that cannot be saved is not minted, and the error says why.
    pub fn mint_session(&self) -> io::Result<String> {
        token_urlsafe().and_then(|t| self.sessions.mint(t))
    }

    /// Mint a one-use authenticated handoff code bounded by `owner_web.max_sessions` and `handoff_ttl_s`.
    pub fn mint_handoff(&self) -> String {
        let code = token_urlsafe().unwrap_or_default();
        let ttl = fleetd_infra::time::safe_duration_secs(self.settings.handoff_ttl_s.max(1) as f64);
        let max = self.settings.max_sessions.max(1);
        let mut tables = self.lock_auth();
        prune_expired(&mut tables.handoffs);
        tables
            .handoffs
            .push_back((code.clone(), Instant::now() + ttl));
        while tables.handoffs.len() > max {
            tables.handoffs.pop_front();
        }
        code
    }

    pub fn revoke_session(&self, token: &str) -> bool {
        self.sessions.revoke(token).unwrap_or(false)
    }

    pub fn session_count(&self) -> usize {
        self.sessions.count()
    }

    /// Answer one HTTP/1.1 connection on the Owner Door.
    pub fn handle_stream<S: Read + Write>(&self, stream: &mut S, peer: IpAddr) -> io::Result<()> {
        match read_http_head(stream, self.settings.max_header_bytes)? {
            HeadRead::Head { head, leftover } => {
                let request = parse_request(&head);
                let refused = request.is_err() && is_doubled_header(&head);
                if refused {
                    write_http_response(stream, HttpResponse::plain(400, "bad request"), true)
                } else {
                    let response = {
                        let mut body_stream = io::Cursor::new(leftover).chain(&mut *stream);
                        self.answer(request, &mut body_stream, peer)
                    };
                    match response {
                        Some(response) => write_http_response(stream, response, true),
                        None => Ok(()),
                    }
                }
            }
            HeadRead::TooLarge => write_http_response(stream, json_err(431, "request too large"), true),
            HeadRead::Bad => write_http_response(stream, HttpResponse::plain(400, "bad request"), true),
        }
    }

    fn answer<S: Read>(&self, request: Result<HttpRequest, ()>, body_stream: &mut S, peer: IpAddr) -> Option<HttpResponse> {
        let Ok(req) = request else {
            return None;
        };
        let size = match req.header("content-length") {
            None => 0i64,
            Some(raw) => match raw.parse::<i64>() {
                Ok(size) => size,
                Err(_) if raw.bytes().all(|b| b.is_ascii_digit()) => i64::MAX,
                Err(_) => return None,
            },
        };
        if size < 0 || size as u64 > self.settings.max_body_bytes as u64 {
            return Some(json_err(413, "too large"));
        }
        let mut body = Vec::new();
        if size > 0 {
            body.resize(size as usize, 0);
            if body_stream.read_exact(&mut body).is_err() {
                return None;
            }
        }
        Some(self.route(&req, &body, peer))
    }

    /// `OwnerWeb.route`: Host admission, the canonical-loopback GET redirect, then method dispatch.
    fn route(&self, req: &HttpRequest, body: &[u8], peer: IpAddr) -> HttpResponse {
        if !is_loopback_peer(peer) {
            return json_err(403, LOOPBACK_ONLY);
        }
        let name = match self.check_loopback_host(req.header("host").unwrap_or("")) {
            Ok(name) => name,
            Err(why) => return json_err(403, why),
        };
        let (path, query_raw) = target_path_query(&req.target);
        // Only the page that sends an old address on reads a word with no value ("/forms?account=" adds an account).
        let query = route_query(&query_raw, matches!(path.as_str(), "/" | "/forms"));
        if req.method == "GET" {
            // Keep literal clients and existing browser sessions on their original origin.
            // New browser navigations go to the advertised name before sign-in.
            let canon = self.settings.canonical_name();
            if name != canon && (self.settings.host_name.is_empty()
                || (crate::listen::is_navigation(req.header("sec-fetch-mode"))
                    && !self.valid_owner_session(&cookie_value(req.header("cookie"), SESSION_COOKIE)))) {
                let q = if query_raw.is_empty() { String::new() } else { format!("?{query_raw}") };
                let location = format!("http://{}:{}{path}{q}", host_printable(&canon), self.settings.port);
                return redirect_302(b"Use the owner's canonical loopback address.\n", format!("Location: {location}\r\n"));
            }
            return self.get(&path, &query, req, &name);
        }
        if req.method != "POST" {
            return json_err(405, "method not allowed");
        }
        self.post(&path, req, body, &name)
    }

    fn get(&self, path: &str, query: &Map<String, Value>, req: &HttpRequest, host: &str) -> HttpResponse {
        match path {
            "/auth" => self.auth_get(query, req, host),
            "/" | "/forms" => self.door_page(query, req, host),
            _ if KNOWN_GET_API_ENDPOINTS.contains(&path) => {
                // They answer from the owner's own files, so all of them are his; nothing probes one.
                if !self.is_owner(req) {
                    return crate::signed::refusal();
                }
                let param_val = query.get(get_api_param_name(path)).and_then(Value::as_str).unwrap_or("");
                match self.backend.read_api(path, param_val) {
                    Ok(val) => HttpResponse::json(200, val),
                    Err((status, msg)) => json_err(status, msg),
                }
            }
            _ => json_err(404, "no such page"),
        }
    }

    /// GET /auth: spend the one-use exchange token or handoff code, mint a
    /// session, land on the console (or a local `next`).
    fn auth_get(&self, query: &Map<String, Value>, req: &HttpRequest, host: &str) -> HttpResponse {
        let tok = query.get("token").and_then(Value::as_str).unwrap_or("");
        let once = query.get("once").and_then(Value::as_str).unwrap_or("");
        let spent = (!tok.is_empty() && self.take_exchange(tok)) || (!once.is_empty() && self.take_handoff(once));
        if !spent {
            return self.spent_link(req, host);
        }
        let cookie = match self.mint_session_cookie() {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        let location = match query.get("next").and_then(Value::as_str) {
            Some(next) => local_next(next),
            None => self.console_url_on(host).unwrap_or_else(|| "/".to_owned()),
        };
        redirect_302(b"ok\n", format!("Location: {location}\r\nSet-Cookie: {cookie}\r\n"))
    }

    /// A sign-in link that signs nobody in. A browser gets a page that names the way on, a program the JSON it had; the
    /// same for every link, so it tells nothing about whether one like it was ever made.
    fn spent_link(&self, req: &HttpRequest, host: &str) -> HttpResponse {
        if !req.header("accept").is_some_and(|a| a.contains("text/html")) {
            return json_err(403, "expired, spent or invalid sign-in token");
        }
        let main = r#"<section class="asked-form"><h2>This sign-in link no longer works</h2><p>A link signs in once, and only for a short while.</p><p>Run <code>fleet door</code> again on that computer and open the new link.</p></section>"#;
        let page = crate::render::door_shell("Sign-in link", &self.console_url_on(host).unwrap_or_default(), main);
        HttpResponse { status: 403, ..html_ok(page) }
    }

    /// `OwnerWeb.base_url`: the door's own canonical loopback address.
    fn base_url(&self) -> String {
        format!("http://{}:{}/", host_printable(&self.settings.canonical_name()), self.settings.port)
    }

    // A host-only cookie must land on the same admitted host that set it.
    fn console_url_on(&self, host: &str) -> Option<String> {
        (self.settings.console_port != 0).then(|| {
            format!("http://{}:{}/", host_printable(host), self.settings.console_port)
        })
    }

    fn mint_session_cookie(&self) -> Result<String, HttpResponse> {
        self.mint_session()
            .map(|sess| session_cookie(&sess, self.settings.session_ttl_s))
            .map_err(|e| json_err(503, format!("the owner's session could not be saved ({e}); sign in again")))
    }

    fn owner_html(&self, console: String) -> String {
        let main = SIGN_OUT_PAGE.replacen("@@SLOT0@@", &script_json(&Value::String(console.clone())), 1);
        crate::render::door_shell("Sign out", &console, &main)
    }

    /// GET / on the loopback door keeps its own sign-in and origin.
    /// A form that moved to the page of its subject is opened there, so every old link still lands on what it named. A
    /// session he has here keeps the name he came by, for its cookie is that name's alone; without one every link uses
    /// the console's own name.
    fn door_page(&self, query: &Map<String, Value>, req: &HttpRequest, host: &str) -> HttpResponse {
        let signed_in = self.valid_owner_session(&cookie_value(req.header("cookie"), SESSION_COOKIE));
        let console = if signed_in { self.console_url_on(host) } else { self.console_url_on(&self.settings.canonical_name()) };
        if let (Some(console), Some(to)) = (&console, crate::press::moved(query)) {
            return redirect_302(b"This is on its own page now.\n", format!("Location: {}{to}\r\n", console.trim_end_matches('/')));
        }
        // Signed out already: nothing to press, so say so, and how to come back.
        if !signed_in {
            let main = r#"<section class="asked-form"><h2>You are signed out</h2><p>Sign in with <code>fleet door</code> to change things again.</p><p><a class="lone" href="/">Back to the console</a></p></section>"#;
            return html_ok(crate::render::door_shell("Signed out", &console.unwrap_or_default(), main));
        }
        html_ok(self.owner_html(console.unwrap_or_default()))
    }

    fn post(&self, path: &str, req: &HttpRequest, body: &[u8], host_name: &str) -> HttpResponse {
        if path == "/api/owner/auth" {
            if host_name != self.settings.canonical_name() {
                return json_err(403, format!("sign in on {}", self.base_url()));
            }
            if let Some(why) = self.auth_origin_error(req) {
                return json_coded(403, why, "not_the_owners_page");
            }
            let text = String::from_utf8_lossy(body);
            let Ok(payload) = serde_json::from_str::<Value>(if text.is_empty() { "{}" } else { &text }) else {
                return json_err(400, "the body is JSON");
            };
            let tok = payload.get("token").and_then(Value::as_str).unwrap_or("");
            if !self.take_exchange(tok) {
                return json_coded(403, "expired, spent or invalid sign-in token", "not_the_owners_page");
            }
            return match self.mint_session_cookie() {
                Ok(cookie) => ok_with_cookie(cookie),
                Err(resp) => resp,
            };
        }
        if matches!(path, "/api/owner/signout" | "/api/owner/revoke" | "/api/owner/handoff") {
            if let Some(why) = self.allowed_write(req) {
                return json_coded(403, why, "not_the_owners_page");
            }
            let payload = match parse_json_object(body) {
                Ok(p) => p,
                Err(msg) => return json_err(400, msg),
            };
            if path == "/api/owner/handoff" {
                return HttpResponse::json(200, serde_json::json!({"ok": true, "once": self.mint_handoff()}));
            }
            if path == "/api/owner/revoke" {
                let Some(tok) = payload.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    return json_err(400, "session is required");
                };
                return HttpResponse::json(200, serde_json::json!({"ok": true, "revoked": self.revoke_session(tok)}));
            }
            self.revoke_session(&cookie_value(req.header("cookie"), SESSION_COOKIE));
            return ok_with_cookie(session_cookie("", 0));
        }
        if !KNOWN_POST_ENDPOINTS.contains(&path) {
            return json_err(404, "no such page");
        }
        if let Some(why) = self.allowed_write(req) {
            return json_coded(403, why, "not_the_owners_page");
        }
        let payload = match parse_json_object(body) {
            Ok(p) => p,
            Err(msg) => return json_err(400, msg),
        };
        if let Err(why) = validate_post_shape(path, &payload) {
            return json_coded(400, why, "invalid_shape");
        }
        let private = is_private_route(path);
        match self.backend.write_api(path, Value::Object(payload)) {
            BackendOutcome::Ok(mut val) => {
                let mut said = if private {
                    vec!["The write finished; private values and command output are not retained.".to_owned()]
                } else {
                    extract_said(&val)
                };
                let rid = self.append_receipt(path, 200, "ok", &mut said);
                if private {
                    return HttpResponse::json(200, serde_json::json!({"ok": true, "said": said.join(" "), "receipt": rid}));
                }
                if let Some(obj) = val.as_object_mut() {
                    obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
                    obj.insert("receipt".to_owned(), Value::String(rid));
                    HttpResponse::json(200, val)
                } else {
                    HttpResponse::json(200, serde_json::json!({"ok": true, "receipt": rid, "result": val}))
                }
            }
            BackendOutcome::Refused(why) => self.finish_err(path, private, why, ErrSpec {
                status: 400,
                outcome: "refused",
                private_msg: "The write was refused; private values and command output are not retained.",
                prefix: "Not saved.",
                already: &["Not saved.", "Not saved:", "Not done:", "Not opened:"],
            }),
            BackendOutcome::Conflict(mut val) => {
                let err_msg = val.get("error").and_then(Value::as_str).unwrap_or("conflict").to_owned();
                let mut said = vec![err_msg];
                let rid = self.append_receipt(path, 409, "conflict", &mut said);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("receipt".to_owned(), Value::String(rid));
                    HttpResponse::json(409, val)
                } else {
                    HttpResponse::json(409, serde_json::json!({"error": "conflict", "receipt": rid}))
                }
            }
            BackendOutcome::NotFound(why) => json_err(404, why),
            BackendOutcome::Unknown(why) => self.finish_err(path, private, why, ErrSpec {
                status: 503,
                outcome: "unknown",
                private_msg: "The write's outcome is unknown; private values and command output are not retained.",
                prefix: "Outcome UNKNOWN:",
                already: &["Outcome UNKNOWN:"],
            }),
        }
    }

    fn finish_err(&self, path: &str, private: bool, why: String, spec: ErrSpec) -> HttpResponse {
        let mut said = vec![if private { spec.private_msg.to_owned() } else { why }];
        let rid = self.append_receipt(path, spec.status, spec.outcome, &mut said);
        let error = prefix_once(spec.prefix, spec.already, said.join(" "));
        HttpResponse::json(spec.status, serde_json::json!({"error": error, "code": spec.outcome, "receipt": rid}))
    }

    fn append_receipt(
        &self,
        route: &str,
        status: u16,
        outcome: &str,
        said: &mut Vec<String>,
    ) -> String {
        let record = self.receipt(route, status, outcome, said, "hub:loopback");
        if !self.settings.state_root.as_os_str().is_empty() {
            if let Err(err) = self.write_receipt_locked(&record) {
                said.push(format!("the door's receipt was not written ({err})"));
            }
        }
        record.id
    }

    fn receipt(
        &self,
        route: &str,
        status: u16,
        outcome: &str,
        said: &[String],
        device: &str,
    ) -> WriteReceipt {
        let id = random_bytes::<6>()
            .map(|b| hex_encode(&b))
            .unwrap_or_else(|_| "000000000000".to_owned());
        let ts = UtcTimestamp::now()
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
        let tail_limit = self.settings.receipt_said_tail.max(1);
        let mut extra = Map::new();
        extra.insert("device".into(), Value::String(device.to_owned()));
        WriteReceipt {
            id,
            ts,
            route: route.split(['?', '#']).next().unwrap_or_default().to_owned(),
            status,
            outcome: outcome.to_owned(),
            said: said[said.len().saturating_sub(tail_limit)..].to_vec(),
            extra,
        }
    }

    fn write_receipt_locked(&self, record: &WriteReceipt) -> io::Result<()> {
        if self.settings.state_root.as_os_str().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing receipt state root"));
        }
        let run_dir = self.settings.state_root.join("run");
        fs::create_dir_all(&run_dir)?;
        let lock_path = run_dir.join("owner-writes.jsonl.lock");
        let _guard = LockGuard::exclusive_until(
            &lock_path,
            Instant::now() + self.settings.receipt_lock_wait(),
            self.settings.receipt_lock_poll(),
        )?;
        let receipts_path = run_dir.join("owner-writes.jsonl");
        let mut line = serde_json::to_vec(record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        let mut file = open_no_follow(&receipts_path, OpenOptions::new().create(true).append(true), false)?;
        file.write_all(&line)?;
        file.sync_data()
    }

    fn check_loopback_host(&self, host_header: &str) -> Result<String, &'static str> {
        let Some((name, port)) = door_host_parts(host_header) else {
            return Err(LOOPBACK_ONLY);
        };
        if !LOOPBACK_NAMES.contains(&name.as_str())
            && !crate::listen::host_is_name(host_header, &self.settings.host_name, self.settings.port) {
            return Err(LOOPBACK_ONLY);
        }
        if self.settings.port != 0 && port.is_some_and(|p| p != self.settings.port) {
            return Err(LOOPBACK_ONLY);
        }
        Ok(name)
    }

    fn auth_origin_error(&self, req: &HttpRequest) -> Option<&'static str> {
        let host = req.header("host").unwrap_or("").trim();
        if let Err(why) = self.check_loopback_host(host) {
            return Some(why);
        }
        let expected_origin = format!("http://{}", host.to_lowercase());
        if req.header("origin").map(str::to_lowercase).as_deref() != Some(expected_origin.as_str()) {
            return Some("a write comes from this page's own origin");
        }
        if req.header("sec-fetch-site") != Some("same-origin") {
            return Some("a write comes from the owner's own browser page");
        }
        if req
            .header("content-type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .is_none_or(|v| !v.eq_ignore_ascii_case("application/json"))
        {
            return Some("a write is a JSON body from the page's own script");
        }
        None
    }

    fn allowed_write(&self, req: &HttpRequest) -> Option<&'static str> {
        if let Some(why) = self.auth_origin_error(req) {
            return Some(why);
        }
        (!self.is_owner(req)).then_some("a write carries the owner's bearer or session cookie")
    }

    /// Whether the request carries the door's bearer or a live session.
    fn is_owner(&self, req: &HttpRequest) -> bool {
        req.header("authorization").is_some_and(|auth| token_equal(auth, &format!("Bearer {}", self.bearer)))
            || self.valid_owner_session(&cookie_value(req.header("cookie"), SESSION_COOKIE))
    }

    fn take_exchange(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let mut tables = self.lock_auth();
        if tables.bootstrap_until <= Instant::now() {
            self.rotate_bootstrap_locked(&mut tables);
        }
        if !token_equal(token, &tables.bootstrap_token) {
            return false;
        }
        self.rotate_bootstrap_locked(&mut tables);
        true
    }

    fn take_handoff(&self, code: &str) -> bool {
        let mut tables = self.lock_auth();
        prune_expired(&mut tables.handoffs);
        if let Some(pos) = tables
            .handoffs
            .iter()
            .position(|(stored, _)| token_equal(code, stored))
        {
            tables.handoffs.remove(pos);
            return true;
        }
        false
    }

    fn lock_auth(&self) -> std::sync::MutexGuard<'_, AuthTables> {
        lock_unpoison(&self.auth)
    }
}

struct ErrSpec {
    status: u16,
    outcome: &'static str,
    private_msg: &'static str,
    prefix: &'static str,
    already: &'static [&'static str],
}

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn json_err(status: u16, msg: impl Into<String>) -> HttpResponse {
    HttpResponse::json(status, serde_json::json!({"error": msg.into()}))
}

fn json_coded(status: u16, msg: impl Into<String>, code: &str) -> HttpResponse {
    HttpResponse::json(status, serde_json::json!({"error": msg.into(), "code": code}))
}

fn html_ok(page: String) -> HttpResponse {
    HttpResponse {
        status: 200,
        content_type: "text/html; charset=utf-8".into(),
        body: page.into_bytes(),
        extra_headers: String::new(),
        head_only: false,
    }
}

fn ok_with_cookie(cookie: String) -> HttpResponse {
    HttpResponse {
        status: 200,
        content_type: "application/json; charset=utf-8".into(),
        body: serde_json::to_vec(&serde_json::json!({"ok": true})).unwrap_or_default(),
        extra_headers: format!("Set-Cookie: {cookie}\r\n"),
        head_only: false,
    }
}

fn redirect_302(body: &[u8], extra_headers: String) -> HttpResponse {
    HttpResponse {
        status: 302,
        content_type: "text/plain; charset=utf-8".into(),
        body: body.to_vec(),
        extra_headers,
        head_only: false,
    }
}

fn publish_with_settings(s: &OwnerDoorSettings, token: &str) -> io::Result<()> {
    publish_bootstrap_files(&s.state_root, &s.canonical_name(), s.port, s.console_port, token)
}

fn rotate_tables(s: &OwnerDoorSettings, tables: &mut AuthTables) {
    if let Ok(token) = token_urlsafe() {
        tables.bootstrap_token = token;
    }
    tables.bootstrap_until = Instant::now() + fleetd_infra::time::safe_duration_secs(s.exchange_ttl_s.max(1) as f64);
    if tables.published {
        let _ = publish_with_settings(s, &tables.bootstrap_token);
    }
}

impl OwnerAuthority for OwnerDoor {
    fn record_console_write(&self, path: &str, status: u16, device: &str) -> io::Result<()> {
        let outcome = match status {
            200..=299 => "ok",
            409 => "conflict",
            400..=499 => "refused",
            _ => "unknown",
        };
        // Console responses can contain private values; retain no body or output.
        self.write_receipt_locked(&self.receipt(path, status, outcome, &[], device))
    }

    fn device_read(&self, path: &str, param: &str) -> Result<Value, (u16, String)> {
        self.backend.read_api(path, param)
    }

    fn sign_out_device(&self, token: &str) -> Option<String> {
        self.revoke_session(token).then(|| session_cookie("", 0))
    }

    fn mint_device_cookie(&self, binding: &str) -> Option<String> {
        let token = self.sessions.mint_bound(token_urlsafe().ok()?, binding).ok()?;
        Some(device_cookie(&token, self.settings.device_ttl_s))
    }

    fn valid_device_cookie(&self, token: &str, binding: &str) -> bool {
        self.sessions.valid_bound(token, binding)
    }

    fn renew_device_cookie(&self, token: &str, binding: &str) -> Option<String> {
        self.sessions.renew_bound(token, binding).ok()?
            .then(|| device_cookie(token, self.settings.device_ttl_s))
    }

    fn valid_owner_session(&self, token: &str) -> bool {
        self.sessions.valid(token)
    }

    fn door_url(&self) -> Option<String> {
        (self.settings.port != 0).then(|| self.base_url())
    }

    fn signs_in_owner(&self) -> bool { true }

    fn handoff_cookie(&self, code: &str) -> Option<String> {
        if code.is_empty() || !self.take_handoff(code) { return None; }
        self.mint_session_cookie().ok()
    }
}

fn token_urlsafe() -> io::Result<String> {
    let bytes = random_bytes::<32>()?;
    Ok(base64_url(&bytes))
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

fn prune_expired(table: &mut VecDeque<(String, Instant)>) {
    let now = Instant::now();
    table.retain(|(_, until)| *until > now);
}

/// `_session_cookie`: `fleet_owner=<token>; HttpOnly; SameSite=Strict; Path=/; Max-Age=<ttl>`.
fn session_cookie(token: &str, max_age_s: u64) -> String {
    format!("{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_s}")
}

/// A device's own cookie comes along when something else than the console opens it.
fn device_cookie(token: &str, max_age_s: u64) -> String {
    session_cookie(token, max_age_s).replace("SameSite=Strict", "SameSite=Lax")
}

/// `_local_next`: a path on this door, never another host, scheme or header line.
fn local_next(value: &str) -> String {
    let raw = value;
    if !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains('\\')
        || raw.chars().any(|c| (c as u32) < 0x21 || c as u32 == 0x7f)
    {
        return "/".to_owned();
    }
    raw.to_owned()
}

/// `_script_json`: JSON safe inside an inline <script> — no </script> or
/// <!-- breakout.
fn script_json(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_owned())
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// `_host_of` + the port `_host_allowed` compares: (lowercase name, port?).
fn door_host_parts(raw: &str) -> Option<(String, Option<u16>)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains(|c| "@/\\?# \t\r\n".contains(c)) {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']')?;
        let name = rest[..end].to_lowercase();
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some((name, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((name, Some(port)));
    }
    if raw.matches(':').count() > 1 {
        return None;
    }
    if let Some((name, port)) = raw.split_once(':') {
        if name.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some((name.to_lowercase(), Some(port.parse().ok()?)));
    }
    Some((raw.to_lowercase(), None))
}

fn target_path_query(target: &str) -> (String, String) {
    let no_frag = target.split('#').next().unwrap_or("");
    // absolute-form "scheme://authority/path" or network-path "//authority/path"
    let after = no_frag.find("://").map(|i| &no_frag[i + 3..]).or_else(|| no_frag.strip_prefix("//"));
    let rest = match after {
        Some(a) => a.find('/').map_or("/", |j| &a[j..]),
        None => no_frag,
    };
    match rest.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (rest.to_owned(), String::new()),
    }
}

/// `parse_qs` for the door: percent-decoded, `+` as space, last duplicate
/// wins, and — as parse_qs with keep_blank_values=False — pairs whose decoded
/// key or value is empty are dropped entirely, unless `blank` keeps a key that has no value.
fn route_query(raw: &str, blank: bool) -> Map<String, Value> {
    let mut query = Map::new();
    for pair in raw.split('&').filter(|x| !x.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = url_decode(key);
        let value = url_decode(value);
        if key.is_empty() || (value.is_empty() && !blank) {
            continue;
        }
        query.insert(key, Value::String(value));
    }
    query
}

fn publish_bootstrap_files(
    state_root: &std::path::Path,
    host: &str,
    port: u16,
    console_port: u16,
    token: &str,
) -> io::Result<()> {
    let run_dir = state_root.join("run");
    fs::create_dir_all(&run_dir)?;
    let mut doc = serde_json::json!({
        "host": host,
        "port": port,
        "pid": std::process::id(),
        "bootstrap_token": token,
    });
    if console_port > 0 {
        doc["console_port"] = serde_json::json!(console_port);
    }
    let options = ReplaceOptions { mode: 0o600 };
    let json_path = run_dir.join("ownerweb.json");
    let token_path = run_dir.join("ownerweb.token");
    publish_file(
        &json_path,
        serde_json::to_string(&doc)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .as_bytes(),
        options,
    )?;
    if let Err(err) = publish_file(&token_path, format!("{token}\n").as_bytes(), options) {
        let _ = fs::remove_file(&json_path);
        return Err(err);
    }
    Ok(())
}

/// One 0600 atomic publish; a sync failure after rename still reports the
/// inner io error, matching how the rest of the crate surfaces it.
fn publish_file(path: &std::path::Path, bytes: &[u8], options: ReplaceOptions) -> io::Result<()> {
    replace_atomic(path, bytes, options).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })
}

fn parse_json_object(body: &[u8]) -> Result<Map<String, Value>, &'static str> {
    let val: Value = if body.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_slice(body).map_err(|_| "the body is JSON")?
    };
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("the body is a JSON object"),
    }
}

fn is_private_route(path: &str) -> bool {
    matches!(
        path,
        "/api/owner/accounts"
            | "/api/owner/config"
            | "/api/owner/config/restore"
            | "/api/owner/auth"
    )
}

fn extract_said(val: &Value) -> Vec<String> {
    if let Some(s) = val.get("said").and_then(Value::as_str) {
        return vec![s.to_owned()];
    }
    vec!["Saved.".to_owned()]
}

fn prefix_once(prefix: &str, already: &[&str], msg: String) -> String {
    let trimmed = msg.trim_start();
    if already.iter().any(|p| trimmed.starts_with(p)) {
        msg
    } else if trimmed.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix} {msg}")
    }
}

fn get_api_param_name(path: &str) -> &'static str {
    match path {
        "/api/owner/capacity" | "/api/owner/piece" | "/api/owner/toggle" => "name",
        "/api/owner/skill" | "/api/owner/config" => "path",
        "/api/owner/accounts" | "/api/owner/task/notes" => "id",
        "/api/owner/force-move" => "row",
        "/api/owner/codex-reset" => "member",
        _ => "x",
    }
}

fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

fn req_strs(map: &Map<String, Value>, keys: &[&str]) -> Result<(), String> {
    for &key in keys {
        req_str(map, key)?;
    }
    Ok(())
}

fn req_key(map: &Map<String, Value>, key: &str, msg: &str) -> Result<(), String> {
    if map.contains_key(key) { Ok(()) } else { Err(msg.into()) }
}

/// Validate the JSON payload shape for every one of the 50 domain POST routes.
pub fn validate_post_shape(path: &str, payload: &Map<String, Value>) -> Result<(), String> {
    let keys: &[&str] = match path {
        "/api/decisions/verdict" => &["id", "choice"],
        "/api/decisions/comment" | "/api/owner/task/comment" => &["id", "text"],
        "/api/decisions/deliver"
        | "/api/decisions/withdraw"
        | "/api/decisions/dismiss"
        | "/api/decisions/revise"
        | "/api/owner/store/confirm"
        | "/api/owner/store/reject" => &["id"],
        "/api/decisions/file" => &["title"],
        "/api/owner/chat" | "/api/owner/chat/open" => &["room", "text"],
        "/api/owner/chat/read" => {
            // task/357: one room's mark, or the whole open tab up to the drawing of the page (`tab` + `drawn`).
            if payload.get("tab").is_some() {
                req_str(payload, "tab")?;
                return req_key(payload, "drawn", "drawn is required: the time the page was drawn");
            }
            &["room"]
        }
        "/api/owner/chat/signs" => {
            req_str(payload, "room")?;
            req_key(payload, "rows", "rows is required")?;
            &[]
        }
        "/api/owner/meld/open" => {
            req_str(payload, "topic")?;
            let seats_ok = match payload.get("seats") {
                Some(Value::Array(items)) => !items.is_empty() && items.iter().all(|seat| seat.as_str().is_some_and(|n| !n.trim().is_empty())),
                Some(Value::String(list)) => list.split(',').any(|n| !n.trim().is_empty()),
                _ => false,
            };
            return if seats_ok { Ok(()) } else { Err("seats is a nonempty list of seat names".into()) };
        }
        "/api/owner/dm" => &["seat", "text"],
        "/api/owner/react" => &["room", "id", "emoji"],
        "/api/owner/reply" => &["room", "to", "text"],
        "/api/owner/break-glass" => &["sha", "reason"],
        "/api/owner/kudos" => &["seat", "sticker"],
        "/api/owner/land/keep" | "/api/owner/land/take-out" => &["project", "commit"],
        "/api/owner/seat" => &["seat", "action"],
        "/api/owner/agents" => &["action"],
        "/api/owner/seat/rename" => &["seat", "new"],
        "/api/owner/launch" => &["session"],
        "/api/owner/burn/declare" => &["family", "colour"],
        "/api/owner/projects/state" => &["name", "colour"],
        "/api/owner/projects/add" => &["folder"],
        "/api/owner/projects/lead" => &["name"],
        "/api/owner/projects/account" => &["name", "ask"],
        "/api/owner/projects/team" | "/api/owner/modules/preset" => &["name"],
        "/api/owner/ship/mode" => &["project", "mode"],
        "/api/owner/models"
        | "/api/owner/experts"
        | "/api/owner/reboot-plan"
        | "/api/owner/modules/loo"
        | "/api/owner/homes" => &["action"],
        "/api/owner/toggle" | "/api/owner/piece" => &["name", "action"],
        "/api/owner/skill" => &["path", "action"],
        "/api/owner/accounts" => &["action", "id"],
        "/api/owner/config/restore" => &["path", "backup"],
        "/api/owner/force-move" => &["row", "to", "reason"],
        "/api/owner/codex-reset" => &["member"],
        "/api/owner/furlough/recall" => &[],
        "/api/owner/modules/switch" => &["piece", "state", "expected"],
        "/api/owner/guard" => &["id", "mode", "expected"],
        "/api/owner/outward" => &["project", "mode", "expected"],
        "/api/owner/prune" => &["sid"],
        "/api/owner/node" => {
            req_strs(payload, &["node", "action"])?;
            return match payload.get("action").and_then(Value::as_str) {
                Some("free" | "down" | "up") => Ok(()),
                _ => Err("action must be \"free\", \"down\" or \"up\"".into()),
            };
        }
        "/api/owner/posture" => {
            if !matches!(req_str(payload, "action")?, "away" | "back" | "notice" | "clear") {
                return Err("action must be \"away\", \"back\", \"notice\" or \"clear\"".into());
            }
            return Ok(());
        }
        "/api/owner/capacity/set" => {
            req_str(payload, "name")?;
            return req_key(payload, "n", "n is required");
        }
        "/api/owner/settings" => {
            req_str(payload, "key")?;
            return req_key(payload, "value", "value is required");
        }
        "/api/owner/actuators" => {
            return if payload.is_empty() { Err("actuator update payload is required".into()) } else { Ok(()) };
        }
        "/api/owner/config" => {
            req_str(payload, "path")?;
            return if payload.get("content").is_some_and(Value::is_string) { Ok(()) } else { Err("content string is required".into()) };
        }
        "/api/owner/friction/dial" => {
            return if payload.get("value").is_some_and(Value::is_number) { Ok(()) } else { Err("numeric value is required".into()) };
        }
        "/api/owner/cwd" => {
            req_str(payload, "sid")?;
            return req_key(payload, "cwd", "cwd is required (path or null)");
        }
        _ => return Err(format!("unknown route {path}")),
    };
    req_strs(payload, keys)
}
