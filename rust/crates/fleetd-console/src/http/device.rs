//! Device identity comes from the server's local peer lookup, never the request.
//! The viewer list admits reads, not sign-in. No loopback bootstrap here: a program
//! running as the same Linux user could press that button too. The owner-door hook
//! constrains cooperating agents but is not evidence of a human at the keyboard.
use super::{cookie_for_listener, cookie_value, token_equal, Console, HttpRequest, HttpResponse};
use crate::listen::ListenerKind;
use fleetd_infra::device_map;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

pub(super) const SIGN_IN: &str = "/api/owner/device";
pub(super) const SIGN_OUT: &str = "/api/owner/signout";
pub(super) const CONTROLS: &str = "/owner/";

// Only the existing decisions page's owner actions. Never mount the loopback
// door's auth, handoff, private data or credential-management interfaces here.
pub(super) fn control_post(path: &str) -> bool {
    matches!(
        path,
        SIGN_OUT
            | "/api/owner/settings"
            | "/api/owner/posture"
            | "/api/owner/seat"
            | "/api/owner/seat/rename"
            | "/api/owner/kudos"
            | "/api/owner/burn/declare"
            | "/api/owner/capacity/set"
    )
}

pub(super) fn control_get(path: &str) -> bool {
    matches!(
        path,
        CONTROLS
            | "/api/decisions"
            | "/api/owner/posture"
            | "/api/owner/burn/families"
            | "/api/owner/capacity"
    )
}
pub(super) type Lookup = Arc<dyn Fn(SocketAddr) -> Option<DeviceMatch> + Send + Sync>;

pub enum DeviceMatch {
    Verified(OwnerDevice),
    MissingWorker(String),
    Unidentified(&'static str),
}

pub struct OwnerDevice {
    pub(super) binding: String,
    /// The daemon's current name for it, to show its owner. It admits nothing: `binding` does.
    pub(super) name: String,
}

impl OwnerDevice {
    /// The caller supplies fresh effective settings, a complete Fab register and the
    /// local daemon's verified (login, stable node ID, current name) for this socket.
    pub fn verified(
        settings: &Map<String, Value>,
        workers: &BTreeSet<String>,
        (login, id, name): (String, String, String),
    ) -> Option<DeviceMatch> {
        let owners = device_map::pairs(settings.get("console.owner_devices"));
        let excluded = device_map::pairs(settings.get(device_map::KEY))?;
        let hand_listed = owners.as_ref().is_some_and(|o| o.get(id.as_str()).copied() == Some(login.as_str()));
        let owner_login = login_ok(settings, &login);
        // The hand list stays an override: when `console.owner_devices` is set and malformed,
        // the console refuses every device exactly as before the login list existed.
        let list_malformed = settings.contains_key("console.owner_devices") && owners.is_none();
        if list_malformed
            || !(hand_listed || owner_login)
            || excluded.contains_key(id.as_str())
            || name.is_empty()
            || name.len() > 255
            || name.contains(char::is_control)
        {
            return None;
        }
        // A new or offline worker with no owner-confirmed alias mapping closes the
        // door rather than silently assuming that an SSH alias is a DNS identity.
        let mapped: BTreeSet<_> = excluded.values().copied().collect();
        if let Some(worker) = workers.iter().find(|w| !mapped.contains(w.as_str())) {
            if worker.is_empty() || worker.len() > 255 || worker.contains(char::is_control) {
                return None;
            }
            return Some(DeviceMatch::MissingWorker(worker.clone()));
        }
        Some(DeviceMatch::Verified(Self {
            binding: format!("{login}/{id}"),
            name,
        }))
    }
}

fn login_ok(settings: &Map<String, Value>, login: &str) -> bool {
    let Some(arr) = settings.get("console.owner_logins").and_then(Value::as_array) else {
        return false;
    };
    arr.iter().any(|word| {
        let Some(word) = word.as_str() else { return false };
        let word = word.trim();
        !word.is_empty()
            && !word.contains(char::is_whitespace)
            && !word.contains(char::is_control)
            && word == login
    })
}

pub fn unidentified(why: &'static str) -> DeviceMatch {
    DeviceMatch::Unidentified(why)
}

impl Console {
    pub fn with_owner_device_lookup(mut self, lookup: Lookup) -> Self {
        self.owner_device = Some(lookup);
        self
    }

    /// Run on the existing fixed pool rather than starting a thread per request.
    /// A queued lookup that outlives its request never starts, or grants access.
    pub(super) fn lookup_device(&self, peer: SocketAddr) -> Option<DeviceMatch> {
        let lookup = Arc::clone(self.owner_device.as_ref()?);
        let deadline = std::time::Instant::now().checked_add(self.settings.request_timeout())?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if !self.fills.submit(Box::new(move || {
            if std::time::Instant::now() < deadline {
                let _ = tx.send(lookup(peer));
            }
        })) {
            return None;
        }
        let result = rx
            .recv_timeout(deadline.checked_duration_since(std::time::Instant::now())?)
            .ok()?;
        deadline.checked_duration_since(std::time::Instant::now())?;
        result
    }

    // The separate owner form is available with the shipped inline policy.
    // A restricted site must name each additional route explicitly.
    pub(super) fn default_inline_policy(&self) -> bool {
        let routes = &self.settings.write_routes;
        let defaults = crate::registry::CONSOLE_WRITE_ROUTES;
        routes.len() == defaults.len() && defaults.iter().all(|path| routes.contains(*path))
    }

    pub(super) fn device_cookie(
        &self,
        request: &HttpRequest,
        device: &OwnerDevice,
    ) -> Option<String> {
        let token = cookie_value(request.header("cookie"), "fleet_owner");
        if token.is_empty() {
            return None;
        }
        self.authority.renew_device_cookie(&token, &device.binding)
    }

    pub(super) fn controls_response(
        &self,
        target: &super::Target,
        request: &HttpRequest,
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
    ) -> HttpResponse {
        let Some(cookie) = device.and_then(|d| self.device_cookie(request, d)) else {
            return HttpResponse::plain(403, "Sign in on this device from the console first.");
        };
        let mut response = if target.path == CONTROLS {
            // The shared door page opens sections from location.search. Only
            // serve links whose controls are mounted on the device console.
            if !target.query.keys().all(|key| {
                matches!(key.as_str(), "setting" | "seat" | "held" | "action" | "because" | "until" | "cap" | "declare")
            }) {
                return HttpResponse::plain(404, "No such device control.");
            }
            let Some(page) = self.authority.device_controls(&self.write_token) else {
                return HttpResponse::plain(404, "no such page");
            };
            HttpResponse {
                status: 200,
                content_type: "text/html; charset=utf-8".into(),
                body: page.into_bytes(),
                extra_headers: String::new(),
                head_only: false,
            }
        } else {
            let name = target
                .query
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            match self.authority.device_read(&target.path, name) {
                Ok(body) => HttpResponse::json(200, body),
                Err((status, why)) => HttpResponse::json(status, json!({"error":why})),
            }
        };
        response.extra_headers = format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie, listener));
        response
    }

    pub(super) fn device_page(
        &self,
        request: &HttpRequest,
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
    ) -> HttpResponse {
        let refused =
            || HttpResponse::json(403, json!({"error":"Sign in on an enrolled owner device."}));
        let Some(device) = device else {
            return refused();
        };
        if !same_page(request, listener)
            || request.header("x-fleet-device") != Some("sign-in")
            || request.header("content-length") != Some("0")
            || !self.authority.signs_in_owner()
        {
            return refused();
        }
        let Some(cookie) = self
            .device_cookie(request, device)
            .or_else(|| self.authority.mint_device_cookie(&device.binding))
        else {
            return refused();
        };
        if self
            .authority
            .record_console_write(SIGN_IN, 200, &device.binding)
            .is_err()
        {
            return HttpResponse::json(
                503,
                json!({"error":"Could not record sign-in. No cookie returned."}),
            );
        }
        let mut response = HttpResponse::json(200, json!({"ok":true}));
        response.extra_headers = format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie, listener));
        response
    }

    pub(super) fn device_write(
        &self,
        request: &HttpRequest,
        device: &OwnerDevice,
        listener: ListenerKind,
    ) -> Option<String> {
        if !same_page(request, listener) || !token_equal(request.header("x-fleet-page")?, &self.write_token) {
            return None;
        }
        self.device_cookie(request, device)
    }
}

// Host has already passed Console::admitted. Fetch metadata is not always sent
// on tailnet addresses. Require exact Origin and a custom header even then;
// a present cross-site signal is never accepted. The scheme is the listener's
// own: the TLS door's page origin is `https://host:tls_port`, the plaintext
// tailnet door keeps `http://host:port` — Host already carries that port.
fn same_page(request: &HttpRequest, listener: ListenerKind) -> bool {
    let (Some(host), Some(origin)) = (request.header("host"), request.header("origin")) else {
        return false;
    };
    let scheme = if listener == ListenerKind::TailnetTls { "https" } else { "http" };
    origin.eq_ignore_ascii_case(&format!("{scheme}://{host}"))
        && request
            .header("sec-fetch-site")
            .is_none_or(|v| v == "same-origin")
        && (request
            .header("content-type")
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
            || super::voice_audio_request(request))
}
