//! The hub gets a narrow, per-tab capability, never an owner session. The
//! comparison code and request id are public labels; neither admits a write.
use super::*;
use crate::sessions::windows::{Approved, WindowKind, Windows, APPROVED_MAX};
use crate::settings::WINDOW_TTL;
use fleetd_chat::owner_cards::{By, WINDOW_DOOR, WINDOW_REFUSAL};
use serde_json::json;

const HEADER: &str = "x-fleet-window";
const VERDICT: &str = "/api/decisions/verdict";
const DM: &str = "/api/owner/dm";
const CHAT: &[&str] = &["/api/owner/chat", "/api/owner/reply", DM, "/api/owner/react"];

/// All that a window of kind Call writes. `console.write_routes` can take one away and adds none. `DM` goes to the voice front's
/// lane alone, and all of it stands only while no agent of the roster has the voice front's name ([`ChatPage::front_seat`]).
const CALL_WRITES: &[&str] = &[DM, VOICE_WARM_PATH, VOICE_CALL_PATH, VOICE_STT_PATH, VOICE_EOT_PATH, VOICE_TTS_PATH];
/// All that it reads is one address ([`Console::call_reads`]), asked with these alone; any other is answered as to a visitor.
const CALL_QUERY: &[&str] = &["stream", "said", "max_events", "call"];
/// What of that page's facts it is drawn: the lane and the voice, never the list of rooms and lanes or the agents' names.
const CALL_FACTS: &[&str] = &["room", "write", "voice", "window", "status"];

pub(super) fn call_page(facts: &mut Map<String, Value>) {
    facts.retain(|key, _| CALL_FACTS.contains(&key.as_str()));
    if let Some(room) = facts.get_mut("room").and_then(Value::as_object_mut) {
        room.retain(|key, _| !matches!(key.as_str(), "sent_from" | "presence" | "said"));
    }
}

/// What the look behind a window needs, owned: a turn or a stream asks the same question long after its request.
#[derive(Clone)]
pub(super) struct Door {
    pub(super) windows: Arc<Windows>,
    enrolment: Arc<enrolment::Ledger>,
    global: PathBuf,
    max_bytes: usize,
    pub(super) lookup: device::Lookup,
    pub(super) fills: std::sync::Weak<FillPool>,
    pub(super) timeout: Duration,
    /// Whether there are calls at all: windows, and a program that speaks them. Without, a Call window left from before opens
    /// nothing and what a call left behind is told to nobody.
    calls: bool,
}

impl Door {
    /// End every window whose approving device the owner took off his list since, also when it is back on it. False: his lists
    /// or their history did not read, so no window may write until they do, and none is ended.
    fn end_untrusted(&self, time: u64) -> bool {
        self.enrolment.read(&self.global, self.max_bytes)
            .is_ok_and(|lists| self.windows.end_gone(time, |binding, since| lists.gone(binding, since)).is_ok())
    }

    /// The window `find` finds, while its device is still at the address it approved from, and his.
    pub(super) fn stands(&self, find: impl Fn(u64) -> io::Result<Option<Approved>>) -> Option<Approved> {
        if !self.end_untrusted(now()?) {
            return None;
        }
        let saved = find(now()?).ok()?.filter(|w| self.calls || w.kind == WindowKind::Tab)?;
        match device::look_up(&self.lookup, &*self.fills.upgrade()?, self.timeout, saved.peer)? {
            DeviceMatch::Verified(current) if current.binding == saved.binding => {}
            // The daemon and the lists both read: another device is at that address, or this one is not the owner's.
            DeviceMatch::Verified(_) | DeviceMatch::NotEnrolled | DeviceMatch::Listed(_) => {
                let _ = self.windows.sign_out(&saved.binding, now()?);
                return None;
            }
            // Nobody knows just now: refused, and nothing ends.
            DeviceMatch::MissingWorker(_) | DeviceMatch::Unidentified(_) => return None,
        }
        // A concurrent End or expiry while the lookup ran wins.
        find(now()?).ok()?.filter(|a| a.id == saved.id)
    }

    fn call_gate(&self, id: &str) -> PostGate {
        let (door, id) = (self.clone(), id.to_owned());
        PostGate::new(move || door.stands(|now| Ok(door.windows.call(now)?.filter(|w| w.id == id))).is_some())
    }
}

pub(super) fn now() -> Option<u64> {
    UtcTimestamp::now()?.unix_parts().0.try_into().ok()
}

fn unavailable() -> HttpResponse {
    HttpResponse::json(
        503,
        json!({"error":"Could not confirm window status. Check Windows before retrying."}),
    )
}

fn denied() -> HttpResponse {
    HttpResponse::json(403, json!({"error":WINDOW_REFUSAL}))
}

fn result(value: io::Result<Value>) -> HttpResponse {
    match value {
        Ok(body) => HttpResponse::json(200, body),
        Err(e) if e.kind() == io::ErrorKind::NotFound => HttpResponse::json(
            409,
            json!({"error":"Request expired or replaced. Compare the current code."}),
        ),
        Err(_) => unavailable(),
    }
}

impl Console {
    pub(super) fn windows_enabled(&self) -> bool {
        self.tailnet.is_some()
            && self.owner_device.is_some()
            && self.authority.signs_in_owner()
            && self
                .settings
                .write_routes
                .iter()
                .any(|p| p == VERDICT || CHAT.contains(&p.as_str()))
    }

    /// How long the next approval counts, in seconds; 0: until he signs out. Read on use from the settings the owner writes, so
    /// a choice made on Settings needs no restart. What does not read, or is out of range, is the shipped default.
    pub(super) fn window_ttl(&self) -> u64 {
        let Some(decisions) = &self.decisions else { return self.settings.window_ttl_s };
        let stored = crate::owner_writes::settings_product(decisions).ok().and_then(|p| p.lookup(WINDOW_TTL, None));
        let mut settings = crate::ConsoleSettings::default();
        settings.apply_overrides(&stored.map(|(value, _)| (WINDOW_TTL.to_owned(), fleetd_store::settings::val::to_serde(&value))).into_iter().collect());
        settings.window_ttl_s
    }

    /// None where nobody looks a device up, so no window writes.
    pub(super) fn door(&self) -> Option<Door> {
        Some(Door {
            windows: Arc::clone(&self.windows),
            enrolment: Arc::clone(&self.enrolment),
            global: self.decisions.as_ref().map_or_else(|| self.store.global_dir(), |d| d.global_dir().to_path_buf()),
            max_bytes: self.settings.max_json_document_bytes,
            lookup: Arc::clone(self.owner_device.as_ref()?),
            fills: Arc::downgrade(&self.fills),
            timeout: self.settings.request_timeout(),
            calls: self.windows_enabled() && !self.settings.call_program.is_empty(),
        })
    }

    // Look up the original approving peer again using the same current enrollment
    // and worker exclusion policy. Never take its identity from the requester.
    pub(super) fn active_window(&self, request: &HttpRequest) -> Option<Approved> {
        let token = request.header(HEADER)?;
        if !self.windows_enabled() {
            return None;
        }
        let door = self.door()?;
        door.stands(|now| door.windows.active(token, now))
    }

    /// Whether the Call window `id` stands, asked anew at each use: by a turn before each row, by a stream while it runs, and by
    /// what tells the lead of a call that is over.
    pub(super) fn call_gate(&self, id: &str) -> Option<PostGate> {
        self.door().map(|door| door.call_gate(id))
    }

    /// At the start of a listener, before any request; the first one counts. What a call left behind asks the windows, and the
    /// end of a Call window, whatever ended it ([`Windows::on_call_over`]), ends the call here. This is the one place to stop
    /// more of it. Where nobody looks a device up, no call stands.
    pub(crate) fn bind_calls(&self) {
        let Some(chat) = &self.chat else { return };
        let door = self.door();
        chat.bind_calls(Arc::new(move |id: &str| door.as_ref().map_or_else(|| PostGate::new(|| false), |door| door.call_gate(id))));
        let (chat, line) = (Arc::downgrade(chat), Arc::clone(&self.calls));
        self.windows.on_call_over(move |window| {
            line.ring();
            if let Some(chat) = chat.upgrade() {
                chat.call_over(window);
            }
        });
    }

    /// Whether a Call window may read `target`: the voice front's own lane as its page draws it, and the live stream of it.
    pub(super) fn call_reads(&self, target: &Target) -> bool {
        let lane = self.chat.as_ref().and_then(|chat| chat.front_seat()).map(|seat| format!("/chat/{}", fleetd_chat::store::dm_room(&seat)));
        lane.is_some_and(|lane| lane == target.path) && target.query.keys().all(|key| CALL_QUERY.contains(&key.as_str()))
    }

    /// Everything a Call window writes ([`CALL_WRITES`]).
    fn call_post<S: Read>(&self, path: &str, request: &HttpRequest, stream: &mut S) -> HttpResponse {
        let named = CALL_WRITES.contains(&path) && self.settings.write_routes.contains(path);
        let chat = self.chat.as_ref().filter(|chat| named && token_equal(request.header("x-fleet-page").unwrap_or(""), &self.write_token) && chat.front_seat().is_some());
        let (Some(chat), Some(active)) = (chat, self.active_window(request).filter(|w| w.kind == WindowKind::Call)) else {
            drain_content_length(stream, request, self.settings.max_request_bytes);
            return denied();
        };
        if path != DM {
            self.sweep_voice_recordings();
        }
        let response = match path {
            VOICE_STT_PATH => self.answer_voice_stt(request, stream),
            VOICE_EOT_PATH => self.answer_voice_eot(request, stream),
            _ => match self.write_payload(request, stream) {
                Err(response) => return response,
                Ok(Value::Object(fields)) if path == DM => {
                    let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
                    let (status, body) = chat.call_dm(&fields, &active.id);
                    HttpResponse::json(status, body)
                }
                Ok(Value::Object(fields)) => self.answer_voice(path, &fields, Some(&active.id)),
                Ok(_) => return HttpResponse::json(400, json!({"error":"Expected a JSON object."})),
            },
        };
        self.with_write_receipt(path, response, &format!("phone call {} · {}", active.id, active.binding))
    }

    pub(super) fn window_post<S: Read>(
        &self,
        path: &str,
        request: &HttpRequest,
        stream: &mut S,
        addr: SocketAddr,
        listener: ListenerKind,
        device: Option<&OwnerDevice>,
    ) -> HttpResponse {
        let action = path.strip_prefix("/api/window/");
        let header = request.header(HEADER);
        // A window of the hub, from this door's own page.
        let peer = normalize_ip(addr.ip());
        let local = self.drawn_on_hub(listener, peer)
            && if listener == ListenerKind::Loopback {
                self.check_loopback_page(request, peer).is_ok()
            } else {
                device::same_page(request, listener)
            };
        let remote = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
            && device.is_some()
            && header.is_none();
        if !self.windows_enabled() || !(local || remote) {
            drain_content_length(stream, request, self.settings.max_request_bytes);
            return denied();
        }
        let held = header.filter(|_| local).and_then(|token| self.windows.active(token, now()?).ok()?);
        if held.is_some_and(|w| w.kind == WindowKind::Call) {
            return self.call_post(path, request, stream);
        }
        let mut payload = match self.write_payload(request, stream) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let Some(fields) = payload.as_object_mut() else {
            return HttpResponse::json(400, json!({"error":"Expected a JSON object."}));
        };
        let Some(time) = now() else {
            return unavailable();
        };
        if let Some(d) = device.filter(|_| remote) {
            // Recheck the device session after the body arrives, serialized with
            // sign-out. An earlier sign-in check is not an approval.
            let Ok(_serial) = self.window_changes.lock() else {
                return unavailable();
            };
            // Letting a window in, or a phone call, is signing it in.
            let right = if matches!(action, Some("list" | "call")) { To::ReadPage } else { To::SignIn };
            let Some(cookie) = self.device_write(request, d, listener, Some(right)) else {
                return denied();
            };
            let id = fields.get("id").and_then(Value::as_str).unwrap_or("");
            if let Some(door) = self.door() {
                door.end_untrusted(time);
            }
            let mut response = match action {
                Some("list") => result(self.windows.list(time)),
                Some("approve") => match self.windows.approve(id, &d.binding, &d.name, addr, time, self.window_ttl()) {
                    Ok(None) => HttpResponse::json(409, json!({"error": format!("{APPROVED_MAX} windows are approved already. End one first, then approve this one.")})),
                    done => result(done.map(Option::unwrap_or_default)),
                },
                Some("decline") => result(self.windows.decline(id, time)),
                Some("end") => result(self.windows.end(id, time)),
                // The line his phone calls in on. "call-on" is a press on the phone itself, and gives that one device the one Call
                // window, in the place of the one before. The hub's own address never is a phone.
                Some("call") => result(self.calls_state(d, addr, time)),
                Some("call-on") => {
                    if self.settings.call_program.is_empty() || self.drawn_on_hub(listener, peer) || !self.is_phone(addr, d) {
                        return HttpResponse::json(403, json!({"error":"Press this on the phone that will call."}));
                    }
                    let granted = self.windows.grant_call(&d.binding, &d.name, addr, time, self.window_ttl());
                    self.calls.ring();
                    result(granted.and_then(|()| self.calls_state(d, addr, time)))
                }
                // Call pressed in an agent's own chat, or on the Voice page (no seat), by the one device that may call.
                Some("call-for") => {
                    let seat = fields.get("seat").and_then(Value::as_str).unwrap_or("");
                    let his = self.windows.call(time).is_ok_and(|w| w.is_some_and(|w| w.binding == d.binding));
                    // One that comes late, with its call up already, would stand for the next call.
                    if !his || self.calls.told().up_since.is_some() || !(seat.is_empty() || self.chat.as_ref().is_some_and(|chat| chat.can_call(seat))) {
                        return HttpResponse::json(403, json!({"error":"No call can go to that agent from here."}));
                    }
                    self.calls.next_is_for(&d.binding, seat);
                    HttpResponse::json(200, json!({"ok": true}))
                }
                Some("call-off") => {
                    self.calls.next_is_for(&d.binding, "");
                    let ended = self.windows.call(time).and_then(|w| w.map_or(Ok(Value::Null), |w| self.windows.end(&w.id, time)));
                    result(ended.and_then(|_| self.calls_state(d, addr, time)))
                }
                // The call that is up ends; the window stands. The line's own thread ends it, so the answer may still name it.
                Some("call-end") => {
                    self.calls.end();
                    result(self.calls_state(d, addr, time))
                }
                _ => return denied(),
            };
            if matches!(action, Some("call-on" | "call-off" | "call-end" | "call-for")) {
                response = self.with_write_receipt(path, response, &format!("{} · calls", d.binding));
            } else if !matches!(action, Some("list" | "call")) {
                let label = format!(
                    "{} · hub window {}",
                    d.binding,
                    if id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) {
                        id
                    } else {
                        "unknown"
                    }
                );
                response = self.with_write_receipt(path, response, &label);
            }
            response
                .extra_headers
                .push_str(&format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie, listener)));
            return response;
        }
        let Some(token) = header.filter(|_| local) else {
            return denied();
        };
        match action {
            Some("request") if token == "request" => {
                let Some(door) = &self.tailnet else { return denied() };
                let address = self
                    .hub_https_base()
                    .unwrap_or_else(|| SocketAddr::new(door.bind_ip, self.settings.port).to_string());
                return result(self.windows.request(
                    &address,
                    time,
                    self.settings.window_request_s,
                ));
            }
            Some("status") => {
                let stands = self.active_window(request).is_some();
                let response = self.windows.status(token, time);
                if !stands && response.as_ref().is_ok_and(|v| v["state"] == "approved") {
                    // It stands, but its device could not be looked up just now. It writes nothing meanwhile, and the tab
                    // keeps it: only an ended approval is told as ended.
                    return unavailable();
                }
                return result(response);
            }
            Some("end") => {
                let label = self
                    .windows
                    .active(token, time)
                    .ok()
                    .flatten()
                    .map(|a| window_label(&a));
                let response = result(self.windows.end_window(token, time));
                return self.with_write_receipt(
                    path,
                    response,
                    label.as_deref().unwrap_or("hub:window"),
                );
            }
            Some(_) => return denied(),
            None => {}
        }
        if !self.settings.write_routes.contains(path)
            || !token_equal(
                request.header("x-fleet-page").unwrap_or(""),
                &self.write_token,
            )
        {
            return denied();
        }
        let Some(active) = self.active_window(request).filter(|w| w.kind == WindowKind::Tab) else {
            return HttpResponse::json(403, json!({"error":"This window is not approved now. Nothing was recorded."}));
        };
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
        // No fallback to the general writer. Each arm goes to the same domain
        // operation as a personal device, but carries server-assigned provenance.
        let response = match (path, &self.decisions, &self.chat) {
            (VERDICT, Some(store), _) => {
                let (status, body) = store.verdict_route(fields, By::Owner(WINDOW_DOOR), None);
                HttpResponse::json(status, body)
            }
            ("/api/owner/react", _, Some(chat)) => {
                let (status, body) = chat.react(fields, None);
                HttpResponse::json(status, body)
            }
            (_, _, Some(chat)) if CHAT.contains(&path) => {
                let (status, body) = chat.window_message(path, fields);
                HttpResponse::json(status, body)
            }
            _ => denied(),
        };
        self.with_write_receipt(path, response, &window_label(&active))
    }
}

fn window_label(active: &Approved) -> String {
    format!("{WINDOW_DOOR} {} · {}", active.id, active.binding)
}
