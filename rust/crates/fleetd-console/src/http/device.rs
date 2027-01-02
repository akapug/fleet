//! Device identity comes from the server's local peer lookup, never the request.
//! The viewer list admits reads, not sign-in. No loopback bootstrap here: a program
//! running as the same Linux user could press that button too. The owner-door hook
//! constrains cooperating agents but is not evidence of a human at the keyboard.
use super::{cookie_for_listener, cookie_value, holds, token_equal, Console, HttpRequest, HttpResponse};
use crate::listen::ListenerKind;
use crate::people::Listed;
use fleetd_infra::device_map;
use fleetd_room::people::To;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

pub(super) const SIGN_IN: &str = "/api/owner/device";
pub(super) const SIGN_OUT: &str = "/api/owner/signout";
pub(super) const CONTROLS: &str = "/owner/";

// Never mount the loopback door's auth, handoff, private data or credential-management interfaces here.
pub(super) fn control_post(path: &str) -> bool {
    matches!(
        path,
        SIGN_OUT
            | "/api/owner/settings"
            | "/api/owner/posture"
            | "/api/owner/break-glass"
            | "/api/owner/guard" | "/api/owner/outward"
            | "/api/owner/seat"
            | "/api/owner/agents"
            | "/api/owner/seat/rename"
            | "/api/owner/kudos"
            | "/api/owner/burn/declare"
            | "/api/owner/capacity/set"
            | "/api/owner/land/keep"
            | "/api/owner/land/take-out"
            | "/api/owner/projects/team"
            | "/api/owner/projects/add"
            | "/api/owner/projects/lead"
            | "/api/owner/projects/account"
    )
}

/// What the hub's own address presses in place: the above but for signing out, and every form of crate::owner_forms. Signing
/// in, handing a session on and revoking one stay on the owner door alone.
pub(super) fn hub_post(path: &str) -> bool {
    path != SIGN_OUT && control_post(path)
        || matches!(
            path,
            "/api/owner/accounts"
                | "/api/owner/codex-reset"
                | "/api/owner/config"
                | "/api/owner/config/restore"
                | "/api/owner/cwd"
                | "/api/owner/force-move"
                | "/api/owner/friction/dial"
                | "/api/owner/furlough/recall"
                | "/api/owner/homes"
                | "/api/owner/launch"
                | "/api/owner/modules/loo"
                | "/api/owner/modules/preset"
                | "/api/owner/modules/switch"
                | "/api/owner/node"
                | "/api/owner/piece"
                | "/api/owner/projects/state"
                | "/api/owner/reboot-plan"
                | "/api/owner/room/move"
                | "/api/owner/ship/mode"
                | "/api/owner/skill"
                | "/api/owner/store/confirm"
                | "/api/owner/store/reject"
                | "/api/owner/task/comment"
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
    /// The device of somebody on the owner's list of people, by the same proof: `console.visitors` names its login, and neither
    /// the owner's lists nor a worker's hold it. It is nobody's session: http/visitor.rs answers it and nothing else does.
    Listed(Listed),
    /// The daemon named the device and the owner's lists read: it is not his, or it is a worker. Nothing admits on this variant.
    NotEnrolled,
    MissingWorker(String),
    Unidentified(&'static str),
}

pub struct OwnerDevice {
    pub(super) binding: String,
    /// The daemon's current name for it, to show its owner. It admits nothing: `binding` does.
    pub(super) name: String,
    /// Registered workers whose device `console.worker_devices` does not state, none of them named like this device.
    pub(super) unmapped: Vec<String>,
}

/// Whom the owner's list of people says is at the device. The owner's own login and a worker's device are nobody here.
fn listed_person(settings: &Map<String, Value>, binding: &str) -> Option<Listed> {
    let (login, id) = binding.rsplit_once('/')?;
    let list = settings.get(crate::people::KEY).filter(|list| list.as_array().is_some_and(|lines| !lines.is_empty()))?;
    if login_ok(settings, login) || device_map::pairs(settings.get(device_map::KEY))?.contains_key(id) { return None; }
    Listed::find(Some(list), login, binding)
}

impl OwnerDevice {
    /// The caller supplies fresh effective settings, a complete Fab register and the
    /// local daemon's verified (login, stable node ID, current name) for this socket.
    pub fn verified(
        settings: &Map<String, Value>,
        workers: &BTreeSet<String>,
        (login, id, name): (String, String, String),
    ) -> Option<DeviceMatch> {
        let binding = format!("{login}/{id}");
        let listed = if enrolled(settings, &binding)? { None } else {
            let Some(listed) = listed_person(settings, &binding) else { return Some(DeviceMatch::NotEnrolled) };
            Some(listed)
        };
        if name.is_empty() || name.len() > 255 || name.contains(char::is_control) {
            return None;
        }
        let excluded = device_map::pairs(settings.get(device_map::KEY))?;
        let unmapped: Vec<String> = workers.iter().filter(|w| !device_map::states(&excluded, w)).cloned().collect();
        let named_like = |worker: &String| {
            let short = device_map::short_name(worker);
            name.to_ascii_lowercase().strip_prefix(&short).is_some_and(|rest| {
                rest.is_empty() || rest.strip_prefix('-').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
        };
        let set_up = excluded.values().any(|worker| device_map::states(&excluded, worker));
        if let Some(worker) = unmapped.iter().find(|w| !set_up || named_like(w)) {
            // What to do about it is told to the owner alone.
            return Some(if listed.is_some() { DeviceMatch::NotEnrolled } else { DeviceMatch::MissingWorker(worker.clone()) });
        }
        if let Some(listed) = listed {
            return Some(DeviceMatch::Listed(listed));
        }
        Some(DeviceMatch::Verified(Self {
            binding,
            name,
            unmapped,
        }))
    }
}

/// Whether the device `binding` (login/stable node ID) is on one of the owner's lists and on no worker's. None: a list that
/// decides it does not read, so nobody knows. The hand list stays an override: while it is set and malformed, nobody
/// knows of any device, whatever its login. `verified` asks it for a request, enrolment's ledger for a window's past,
/// and the push sender (push.rs) before every send — crate-visible for that last reader.
pub(crate) fn enrolled(settings: &Map<String, Value>, binding: &str) -> Option<bool> {
    let (login, id) = binding.rsplit_once('/')?;
    if !listed(settings, binding)? && !login_ok(settings, login) {
        let reads = settings.get("console.owner_logins").is_none_or(|v| v.as_array().is_some_and(|words| words.iter().all(Value::is_string)));
        return reads.then_some(false);
    }
    Some(!device_map::pairs(settings.get(device_map::KEY))?.contains_key(id))
}

/// Whether `console.owner_devices` names `binding`. None: the list does not read.
fn listed(settings: &Map<String, Value>, binding: &str) -> Option<bool> {
    let (login, id) = binding.rsplit_once('/')?;
    match settings.get("console.owner_devices") {
        None => Some(false),
        list => Some(device_map::pairs(list)?.get(id).copied() == Some(login)),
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
        look_up(self.owner_device.as_ref()?, &self.fills, self.settings.request_timeout(), peer)
    }

    // The separate owner form is available with the shipped inline policy.
    // A restricted site must name each additional route explicitly.
    pub(super) fn default_inline_policy(&self) -> bool {
        &self.settings.write_routes == crate::registry::default_write_routes()
    }

    /// Extend the session bound to this device, for someone who has `right`.
    pub(super) fn device_cookie(
        &self,
        request: &HttpRequest,
        device: &OwnerDevice,
        right: Option<To>,
    ) -> Option<String> {
        if !self.device_holds(request, device, right) {
            return None;
        }
        self.authority.renew_device_cookie(&cookie_value(request.header("cookie"), "fleet_owner"), &device.binding)
    }

    pub(super) fn controls_response(
        &self,
        target: &super::Target,
        request: &HttpRequest,
        device: Option<&OwnerDevice>,
        listener: ListenerKind,
    ) -> HttpResponse {
        let Some(cookie) = device.and_then(|d| self.device_cookie(request, d, Some(To::ReadPage))) else {
            return HttpResponse::plain(403, "Sign in on this device from the console first.");
        };
        let mut response = if target.path == CONTROLS {
            // Every form is on the page of its subject now; an old address leads there.
            let Some(to) = crate::press::moved(&target.query) else {
                return HttpResponse::plain(404, "No such device control.");
            };
            return HttpResponse {
                status: 302,
                content_type: "text/plain; charset=utf-8".into(),
                body: b"This is on its own page now.\n".to_vec(),
                extra_headers: format!("Location: {to}\r\nSet-Cookie: {}\r\n", cookie_for_listener(&cookie, listener)),
                head_only: false,
            };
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
        // The press says whose device this is, not who sits at it: somebody else's session there is never traded for the
        // owner's, and neither is one that nobody answers for. He signs out first.
        let token = cookie_value(request.header("cookie"), "fleet_owner");
        if !matches!(self.session(&token, Some(&device.binding)), Ok(who) if who.is_none() || holds(who.as_ref(), Some(To::ReadPage))) {
            return HttpResponse::json(403, json!({"error":"Somebody else is signed in on this device. Sign out first.","code":"someone_else"}));
        }
        let Some(cookie) = self
            .device_cookie(request, device, Some(To::ReadPage))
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

    fn device_holds(&self, request: &HttpRequest, device: &OwnerDevice, right: Option<To>) -> bool {
        let token = cookie_value(request.header("cookie"), "fleet_owner");
        holds(self.session(&token, Some(&device.binding)).ok().flatten().as_ref(), right)
    }

    pub(super) fn device_write(
        &self,
        request: &HttpRequest,
        device: &OwnerDevice,
        listener: ListenerKind,
        right: Option<To>,
    ) -> Option<String> {
        if !same_page(request, listener) || !token_equal(request.header("x-fleet-page")?, &self.write_token) {
            return None;
        }
        self.device_cookie(request, device, right)
    }

    /// Same checks as [`Self::device_write`], without extending the bound session or returning a cookie.
    pub(super) fn device_write_no_renew(
        &self,
        request: &HttpRequest,
        device: &OwnerDevice,
        listener: ListenerKind,
        right: Option<To>,
    ) -> bool {
        same_page(request, listener)
            && request.header("x-fleet-page").is_some_and(|t| token_equal(t, &self.write_token))
            && self.device_holds(request, device, right)
    }
}

/// [`Console::lookup_device`], also for who asks after its request is over.
pub(super) fn look_up(lookup: &Lookup, fills: &crate::cache::FillPool, timeout: std::time::Duration, peer: SocketAddr) -> Option<DeviceMatch> {
    let lookup = Arc::clone(lookup);
    let deadline = std::time::Instant::now().checked_add(timeout)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if !fills.submit(Box::new(move || {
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

// Host has already passed Console::admitted. Fetch metadata is not always sent
// on tailnet addresses. Require exact Origin and a custom header even then;
// a present cross-site signal is never accepted. The scheme is the listener's
// own: the TLS door's page origin is `https://host:tls_port`, the plaintext
// tailnet door keeps `http://host:port` — Host already carries that port.
pub(super) fn same_page(request: &HttpRequest, listener: ListenerKind) -> bool {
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
            || super::raw_body_request(request))
}
