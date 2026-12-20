//! The hub gets a narrow, per-tab capability, never an owner session. The
//! comparison code and request id are public labels; neither admits a write.
use super::*;
use crate::sessions::windows::Approved;
use fleetd_chat::owner_cards::{By, WINDOW_DOOR, WINDOW_REFUSAL};
use serde_json::json;

const HEADER: &str = "x-fleet-window";
const VERDICT: &str = "/api/decisions/verdict";
const CHAT: &[&str] = &["/api/owner/chat", "/api/owner/reply", "/api/owner/dm", "/api/owner/react"];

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

    // Look up the original approving peer again using the same current enrollment
    // and worker exclusion policy. Never take its identity from the requester.
    pub(super) fn active_window(&self, request: &HttpRequest) -> Option<Approved> {
        let token = request.header(HEADER)?;
        if !self.windows_enabled() {
            return None;
        }
        let saved = self.windows.active(token, now()?).ok()??;
        let DeviceMatch::Verified(current) = self.lookup_device(saved.peer)? else {
            return None;
        };
        if current.binding != saved.binding {
            return None;
        }
        // A concurrent End or expiry while the lookup ran wins.
        self.windows
            .active(token, now()?)
            .ok()?
            .filter(|a| a.id == saved.id)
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
        let local = listener == ListenerKind::Loopback
            && self
                .check_loopback_page(request, normalize_ip(addr.ip()))
                .is_ok();
        let remote = matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls)
            && device.is_some()
            && header.is_none();
        if !self.windows_enabled() || !(local || remote) {
            drain_content_length(stream, request, self.settings.max_request_bytes);
            return denied();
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
            let Some(cookie) = self.device_write(request, d, listener) else {
                return denied();
            };
            let id = fields.get("id").and_then(Value::as_str).unwrap_or("");
            let mut response = match action {
                Some("list") => result(self.windows.list(time)),
                Some("approve") => result(self.windows.approve(
                    id,
                    &d.binding,
                    &d.name,
                    addr,
                    time,
                    self.settings.window_ttl_s,
                )),
                Some("decline") => result(self.windows.decline(id, time)),
                Some("end") => result(self.windows.end(id, time)),
                _ => return denied(),
            };
            if action != Some("list") {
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
                let response = self.windows.status(token, time);
                if response.as_ref().is_ok_and(|v| v["state"] == "approved")
                    && self.active_window(request).is_none()
                {
                    return denied();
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
        let Some(active) = self.active_window(request) else {
            return denied();
        };
        let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), path);
        // No fallback to the general writer. Each arm goes to the same domain
        // operation as a personal device, but carries server-assigned provenance.
        let response = match (path, &self.decisions, &self.chat) {
            (VERDICT, Some(store), _) => {
                let (status, body) = store.verdict_route(fields, By::Owner(WINDOW_DOOR));
                HttpResponse::json(status, body)
            }
            ("/api/owner/react", _, Some(chat)) => {
                let (status, body) = chat.react(fields);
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
