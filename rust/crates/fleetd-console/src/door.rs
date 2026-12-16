//! The Owner Door (`fleetd/ownerweb.py`, `fleetd/ownerforms.py`, `fleetd/ownerold.py`).
//!
//! Owns:
//! - `/auth` one-use bootstrap exchange (`?token=`) and authenticated handoff (`?once=`),
//! - bounded FIFO session and handoff tables (`owner_web.max_sessions`, `session_ttl_s`, `handoff_ttl_s`),
//! - all 18 GET `/api/*` endpoints and all 51 POST endpoints with per-route shape validation,
//! - `503 Outcome UNKNOWN` on ambiguous/timeout/unbound write outcomes,
//! - durable `owner-writes.jsonl` receipts written under `fleetd_infra::fs::LockGuard` with
//!   `fleetd_infra::time::UtcTimestamp` and strict secret redaction (no secret/config echo).

use crate::door_pages::{DOOR_PAGE, FORMS_PAGE};
use crate::http::{
    cookie_value, read_http_head, token_equal, url_decode, write_http_response, HeadRead,
    HttpRequest, HttpResponse, OwnerAuthority,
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

/// gen3 ownerweb.py LOOPBACK_HOSTS, as bare host names.
const LOOPBACK_NAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
const LOOPBACK_ONLY: &str = "the owner's door answers on loopback only";

/// gen3 ownerweb.py EMOJIS: the reactions the door page offers.
const EMOJIS: [&str; 7] = ["👍", "✅", "❤️", "👀", "🎉", "🙏", "❌"];

/// The session-cookie name gen3 mints (`fleet_owner`).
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

/// Domain seam backing the Owner Door's 18 GET `/api/*` reads and 47 domain POST writes.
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
    /// Whether the private CLI discovery files have been published at least once
    /// (gen3 `OwnerWeb._published`); rotations republish only after that.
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
        let sessions = SessionStore::open(&settings.state_root, settings.session_ttl_s, settings.max_sessions);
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

    /// Current one-use bootstrap exchange token, auto-rotating if expired —
    /// gen3's `bootstrap_token` property, whose rotation republishes the
    /// discovery files once publishing has begun.
    pub fn bootstrap_token(&self) -> String {
        let mut tables = self.lock_auth();
        if tables.bootstrap_until <= Instant::now() {
            self.rotate_bootstrap_locked(&mut tables);
        }
        tables.bootstrap_token.clone()
    }

    /// Stop the bootstrap rotation thread and retire in-memory handoffs (gen3 `OwnerWeb.close`).
    pub fn stop(&self) {
        let (lock, cvar) = &*self.stop;
        *lock_unpoison(lock) = true;
        cvar.notify_all();
        let mut tables = self.lock_auth();
        tables.published = false;
        tables.handoffs.clear();
    }

    /// gen3 `_refresh_bootstrap`: keep the published exchange token fresh while
    /// the door idles, so `fleet door` always reads a live token. Exits promptly on `stop()`.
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
                rotate_tables(&settings, &mut tables);
            }
        });
    }

    /// Rotate the exchange token and, once publishing has begun, republish the
    /// discovery files — gen3 `_rotate_bootstrap`, which holds the session lock
    /// across publication so an old writer cannot win a rotation.
    fn rotate_bootstrap_locked(&self, tables: &mut AuthTables) {
        rotate_tables(&self.settings, tables);
    }

    /// gen3 `_publish_bootstrap`: the private CLI discovery files, 0600, atomic —
    /// `<state root>/run/ownerweb.json` and `ownerweb.token`.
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
                let response = {
                    let mut body_stream = io::Cursor::new(leftover).chain(&mut *stream);
                    self.answer(&head, &mut body_stream, peer)
                };
                match response {
                    Some(response) => write_http_response(stream, response, true),
                    // gen3 `_serve` closes with no response on an unreadable
                    // content-length, a short body or a malformed request line
                    // (ValueError/IncompleteReadError -> `pass`).
                    None => Ok(()),
                }
            }
            HeadRead::TooLarge => write_http_response(stream, json_err(431, "request too large"), true),
            HeadRead::Bad => write_http_response(stream, HttpResponse::plain(400, "bad request"), true),
        }
    }

    fn answer<S: Read>(&self, head: &[u8], body_stream: &mut S, peer: IpAddr) -> Option<HttpResponse> {
        let req = parse_door_request(head)?;
        // gen3 `_serve` reads the body for EVERY method before `route` runs;
        // there is no transfer-encoding support — a chunked request simply has
        // no content-length and routes with an empty body.
        let size = match req.header("content-length") {
            None => 0i64,
            Some(raw) => match raw.parse::<i64>() {
                Ok(size) => size,
                // All digits past i64 is still "too large" — gen3's int() has
                // no bound; anything else is int()'s ValueError -> close.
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

    /// `OwnerWeb.route`: Host admission, the canonical-loopback GET redirect,
    /// then method dispatch. `body` is already read, gen3 `_serve` style.
    fn route(&self, req: &HttpRequest, body: &[u8], peer: IpAddr) -> HttpResponse {
        if !is_loopback_peer(peer) {
            return json_err(403, LOOPBACK_ONLY);
        }
        let name = match self.check_loopback_host(req.header("host").unwrap_or("")) {
            Ok(name) => name,
            Err(why) => return json_err(403, why),
        };
        // gen3 routes on `urlsplit(target).path` RAW — percent escapes are not
        // decoded before the route table is asked; the query is parse_qs-decoded.
        let (path, query_raw) = target_path_query(&req.target);
        let query = route_query(&query_raw);
        if req.method == "GET" {
            // Keep literal clients and existing browser sessions on their original origin.
            // New browser navigations go to the advertised name before sign-in.
            let canon = self.settings.canonical_name();
            if name != canon && (self.settings.host_name.is_empty()
                || (crate::listen::is_navigation(req.header("sec-fetch-mode"))
                    && !self.valid_owner_session(&cookie_value(req.header("cookie"), SESSION_COOKIE)))) {
                // gen3 urlunsplit(("http", base_url's netloc, parsed.path,
                // parsed.query, "")): scheme+authority, then the raw path and
                // raw query — never a fragment.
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
            "/auth" => self.auth_get(query, host),
            "/" => self.door_page(req),
            "/forms" => self.forms_page(),
            _ if KNOWN_GET_API_ENDPOINTS.contains(&path) => {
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
    fn auth_get(&self, query: &Map<String, Value>, host: &str) -> HttpResponse {
        let tok = query.get("token").and_then(Value::as_str).unwrap_or("");
        let once = query.get("once").and_then(Value::as_str).unwrap_or("");
        // gen3 `(tok and self._take_exchange(tok)) or (once and self._take_handoff(once))`:
        // a failed exchange still falls through to the handoff code.
        let spent = (!tok.is_empty() && self.take_exchange(tok)) || (!once.is_empty() && self.take_handoff(once));
        if !spent {
            return json_err(403, "expired, spent or invalid sign-in token");
        }
        let cookie = match self.mint_session_cookie() {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        // gen3: `base_url(console.port)` when a console is bound, else "/"; a
        // `next` that survives `_local_next` replaces either.
        let location = match query.get("next").and_then(Value::as_str) {
            Some(next) => local_next(next),
            None => self.console_url_on(host).unwrap_or_else(|| "/".to_owned()),
        };
        redirect_302(b"ok\n", format!("Location: {location}\r\nSet-Cookie: {cookie}\r\n"))
    }

    /// `OwnerWeb.base_url`: the door's own canonical loopback address.
    fn base_url(&self) -> String {
        format!("http://{}:{}/", host_printable(&self.settings.canonical_name()), self.settings.port)
    }

    fn console_url(&self) -> Option<String> {
        self.console_url_on(&self.settings.canonical_name())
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

    /// GET / : the door's decisions page, the verbatim gen3 template; a
    /// signed-out reader gets the "Reading only" line gen3 injects after
    /// `</style>`.
    fn door_page(&self, req: &HttpRequest) -> HttpResponse {
        let console = self.console_url().unwrap_or_default();
        let mut page = DOOR_PAGE
            .replacen("@@SLOT0@@", &script_json(&Value::String(console)), 1)
            .replacen("@@SLOT1@@", &script_json(&serde_json::json!(self.settings.mood_stickers)), 1)
            .replacen("@@SLOT2@@", &script_json(&serde_json::json!(EMOJIS)), 1);
        let token = cookie_value(req.header("cookie"), SESSION_COOKIE);
        if !self.valid_owner_session(&token) {
            page = page.replacen(
                "</style>",
                "</style><p class=\"why\">Reading only: sign in with <code>fleet door</code> to write.</p>",
                1,
            );
        }
        html_ok(page)
    }

    /// GET /forms uses the same console link as the door.
    fn forms_page(&self) -> HttpResponse {
        let console = self.console_url().unwrap_or_default();
        // ownerforms.page fills its one slot with plain `json.dumps`, not
        // ownerweb's `_script_json`.
        let slot = serde_json::to_string(&console).unwrap_or_else(|_| "\"\"".to_owned());
        html_ok(FORMS_PAGE.replacen("@@SLOT0@@", &slot, 1))
    }

    fn post(&self, path: &str, req: &HttpRequest, body: &[u8], host_name: &str) -> HttpResponse {
        if path == "/api/owner/auth" {
            // gen3: `urlsplit("http://"+host).hostname != loopback_host()` —
            // sign-in only on the canonical loopback address.
            if host_name != self.settings.canonical_name() {
                return json_err(403, format!("sign in on {}", self.base_url()));
            }
            if let Some(why) = self.auth_origin_error(req) {
                return json_coded(403, why, "not_the_owners_page");
            }
            // gen3 `json.loads(body.decode() or "{}")`: empty is {}, invalid is
            // 400; a non-dict simply carries no token and lands on the
            // spent-token 403 below.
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
        let id = random_bytes::<6>()
            .map(|b| hex_encode(&b))
            .unwrap_or_else(|_| "000000000000".to_owned());
        let ts = UtcTimestamp::now()
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
        let tail_limit = self.settings.receipt_said_tail.max(1);
        let tail: Vec<String> = if said.len() > tail_limit {
            said[said.len() - tail_limit..].to_vec()
        } else {
            said.clone()
        };
        let record = WriteReceipt {
            id: id.clone(),
            ts,
            route: route.to_owned(),
            status,
            outcome: outcome.to_owned(),
            said: tail,
            extra: Map::new(),
        };
        if !self.settings.state_root.as_os_str().is_empty() {
            if let Err(err) = self.write_receipt_locked(&record) {
                said.push(format!("the door's receipt was not written ({err})"));
            }
        }
        id
    }

    fn write_receipt_locked(&self, record: &WriteReceipt) -> io::Result<()> {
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
        file.flush()
    }

    /// gen3 `_host_allowed`: loopback name, and a spelled port must be this door's own (`port == 0` skips port check).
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

    /// `_auth_origin_error`: loopback Host, this page's own Origin (the raw
    /// Host header lowercased, exactly as gen3 compares it), Sec-Fetch-Site
    /// and a JSON content type — in gen3's order.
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
        let expected_bearer = format!("Bearer {}", self.bearer);
        let has_bearer = req.header("authorization").is_some_and(|auth| token_equal(auth, &expected_bearer));
        let cookie_tok = cookie_value(req.header("cookie"), SESSION_COOKIE);
        if !has_bearer && !self.valid_owner_session(&cookie_tok) {
            return Some("a write carries the owner's bearer or session cookie");
        }
        None
    }

    /// `_take_exchange`: the bootstrap token is one-use — a match rotates it,
    /// and gen3's `_rotate_bootstrap` republishes the discovery files when
    /// publishing has begun, so `run/ownerweb.token` never keeps a spent token.
    /// gen3 reads the `bootstrap_token` PROPERTY inside compare_digest: an
    /// expired token rotates — and republishes — BEFORE the compare, so a
    /// stale presented token can never match.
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
    fn valid_owner_session(&self, token: &str) -> bool {
        self.sessions.valid(token)
    }

    /// gen3 `OwnerWeb.base_url` (fleetd/ownerweb.py:1219-1221): the loopback origin of the bound door.
    fn door_url(&self) -> Option<String> {
        (self.settings.port != 0).then(|| self.base_url())
    }

    fn signs_in_owner(&self) -> bool { true }

    fn handoff_cookie(&self, code: &str) -> Option<String> {
        if code.is_empty() || !self.take_handoff(code) { return None; }
        self.mint_session_cookie().ok()
    }
}

/// `secrets.token_urlsafe(32)`: 32 CSPRNG bytes as unpadded base64url (43
/// chars) — gen3 mints the bearer, sessions, handoffs and the exchange token
/// this way.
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
    // urlsplit(raw) finds no scheme and no netloc for anything starting with
    // a single '/' that survived the checks above ('//' refused, '\\' refused,
    // control bytes refused): gen3 admits it verbatim.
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
/// Rejects userinfo/scheme junk, unbracketed IPv6 and non-numeric ports the
/// way gen3's checks do — including `count(":") > 1` -> refused.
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

/// `urlsplit(target)`'s (path, query), both raw — gen3 routes on the
/// undecoded path and rebuilds redirects from the undecoded query; the
/// fragment never reaches either.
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
/// key or value is empty are dropped entirely.
fn route_query(raw: &str) -> Map<String, Value> {
    let mut query = Map::new();
    for pair in raw.split('&').filter(|x| !x.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = url_decode(key);
        let value = url_decode(value);
        if key.is_empty() || value.is_empty() {
            continue;
        }
        query.insert(key, Value::String(value));
    }
    query
}

/// gen3 `_serve`'s request-line parse, minus its Host requirement: a missing
/// Host is the door's own 403 downstream, not a parse failure. A malformed
/// request line is `None` — gen3's ValueError closes the connection silently.
fn parse_door_request(bytes: &[u8]) -> Option<HttpRequest> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    if first.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let parts = first.split(' ').collect::<Vec<_>>();
    if parts.len() != 3 || parts[2] != "HTTP/1.1" {
        return None;
    }
    let mut headers = std::collections::BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return None;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let clean = value.trim().to_owned();
        // gen3 `_serve`: a second, different Host wins as "" — never a guess.
        if key == "host" && headers.contains_key("host") && headers.get("host") != Some(&clean) {
            headers.insert("host".into(), String::new());
        } else {
            headers.insert(key, clean);
        }
    }
    Some(HttpRequest {
        method: parts[0].to_owned(),
        target: parts[1].to_owned(),
        headers,
    })
}

/// gen3 `_publish_bootstrap`: the private CLI discovery files, 0600, atomic —
/// `<state root>/run/ownerweb.json` and `ownerweb.token`.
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

/// Validate the JSON payload shape for every one of the 47 domain POST routes.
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
        "/api/owner/chat" => &["room", "text"],
        "/api/owner/chat/read" => &["room"],
        "/api/owner/dm" => &["seat", "text"],
        "/api/owner/react" => &["room", "id", "emoji"],
        "/api/owner/reply" => &["room", "to", "text"],
        "/api/owner/kudos" => &["seat", "sticker"],
        "/api/owner/seat" => &["seat", "action"],
        "/api/owner/seat/rename" => &["seat", "new"],
        "/api/owner/launch" => &["session"],
        "/api/owner/burn/declare" => &["family", "colour"],
        "/api/owner/projects/state" => &["name", "colour"],
        "/api/owner/projects/team" | "/api/owner/modules/preset" => &["name"],
        "/api/owner/ship/mode" => &["project", "mode"],
        "/api/owner/models"
        | "/api/owner/experts"
        | "/api/owner/reboot-plan"
        | "/api/owner/modules/loo"
        | "/api/owner/homes" => &["action"],
        "/api/owner/toggle" | "/api/owner/piece" => &["name", "action"],
        "/api/owner/skill" => &["path", "action"],
        "/api/owner/accounts" | "/api/owner/inject/act" => &["action", "id"],
        "/api/owner/config/restore" => &["path", "backup"],
        "/api/owner/force-move" => &["row", "to", "reason"],
        "/api/owner/codex-reset" => &["member"],
        "/api/owner/furlough/recall" => &[],
        "/api/owner/modules/switch" => &["piece", "state", "expected"],
        "/api/owner/prune" => &["sid"],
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
