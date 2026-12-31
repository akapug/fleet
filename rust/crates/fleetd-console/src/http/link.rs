//! The code stands behind a "#", which no browser sends and no server writes down, and the page spends it by a press: a chat
//! program that looks at the link beforehand gets a page with a button and spends nothing.
use super::*;
use crate::people::{Listed, ID};
use serde_json::json;

pub(super) const COME: &str = "/come";
const COOKIE: &str = "fleet_person";
/// Before a person's id in the binding of a browser he came in with; Tailscale names no login so.
const PERSON: &str = "person\0";
const LEAVE: &str = "/api/visitor/leave";
const PAGE: &str = r#"<main class="v"><h1>You were sent a link to this Fleet</h1><p>It works once. This browser is then yours here, until you leave.</p><form id="come"><button>Come in</button></form><p id="said" role="status"></p></main>"#;
const OVER: &str = r#"<main class="v"><h1>You are not let in here now</h1><p>If you were before, what you wrote stays. To come in, ask the person who let you in or sent you the link.</p></main>"#;
const STYLE: &str = "main.v{max-width:30rem;margin:15vh auto;padding:0 16px}#come button{font:inherit;padding:10px 22px;color:var(--accent);background:none;border:1px solid;border-radius:9px}";
const SCRIPT: &str = "const s=document.getElementById('said');let code=location.hash.slice(1);history.replaceState(null,'',location.pathname);\
document.getElementById('come').addEventListener('submit',async e=>{e.preventDefault();try{const r=await fetch('/come',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({code})});\
if(r.ok){location.replace('/chat')}else{s.textContent=(await r.json()).error}}catch{s.textContent='No answer. Try again.'}})";

/// The line of the person a press asks a link for.
pub(super) fn asked<'f>(path: &str, fields: &'f Map<String, Value>) -> Option<&'f str> {
    (path == crate::guards_page::ROUTE && fields.get("mode")? == "link").then(|| fields.get("id")?.as_str()?.strip_prefix(ID)).flatten()
}

impl Console {
    /// The list of people as it stands now.
    pub(super) fn people_now(&self) -> Option<Value> { fleetd_infra::people_list::now(&self.store.global_dir()) }

    /// The person of the list whose browser this is, by the link he came in with.
    pub(super) fn by_link(&self, request: &HttpRequest) -> Option<Listed> {
        let token = cookie_value(request.header("cookie"), COOKIE);
        if token.is_empty() { return None; }
        let one = Listed::standing(self.people_now().as_ref()).into_iter().find(|one| self.authority.is_person(&token, &one.id))?;
        let binding = binding(&one.id);
        Some(one.at(&binding))
    }

    /// Chat, asked for by somebody who may not come in: he reads that and whom to ask, and not the owner's way in. A browser that a
    /// link let in once is known by its cookie; over the network (`unknown`) it is whoever is on no list, once let in or never.
    pub(super) fn let_out(&self, request: &HttpRequest, unknown: bool) -> Option<HttpResponse> {
        let path = request.target.split('?').next().unwrap_or("");
        let asks = matches!(request.method.as_str(), "GET" | "HEAD") && (path == "/" || path == "/chat" || path.starts_with("/chat/"));
        if !asks || !unknown && cookie_value(request.header("cookie"), COOKIE).is_empty() || self.by_link(request).is_some() { return None; }
        // A list that does not read just now took nobody off.
        self.people_now()?;
        Some(HttpResponse {
            status: 403, content_type: "text/html; charset=utf-8".into(), extra_headers: String::new(), head_only: request.method == "HEAD",
            body: crate::render::bare_shell("Not let in", STYLE, "", OVER).into_bytes(),
        })
    }

    /// The one door of whoever is on the list, however he showed who he is.
    pub(super) fn listed_door<S: Read>(&self, mut who: Listed, target: &Target, request: &HttpRequest, body: &mut S, listener: ListenerKind, peer: IpAddr) -> Dispatch {
        // Where the owner's own page may not write in Chat, nobody's does.
        who.writes = self.settings.write_routes.contains("/api/owner/chat");
        // A shared room's own door (`/v1/`) keeps its own list of who is let in.
        if let Some(answer) = self.shared_door(request, body, listener, peer, None) { return answer; }
        if target.path == LEAVE && request.method == "POST" && who.binding.starts_with(PERSON) { return Dispatch::Response(self.leave(request, body, listener)); }
        self.answer_visitor(&who, target, request, body, listener)
    }

    /// GET: a page that knows nobody. POST: the code for a session of that person's browser, once.
    pub(super) fn come<S: Read>(&self, request: &HttpRequest, body: &mut S, listener: ListenerKind, addr: SocketAddr) -> HttpResponse {
        if matches!(request.method.as_str(), "GET" | "HEAD") {
            return HttpResponse {
                status: 200, content_type: "text/html; charset=utf-8".into(), extra_headers: String::new(), head_only: request.method == "HEAD",
                body: crate::render::bare_shell("Come in", STYLE, SCRIPT, PAGE).into_bytes(),
            };
        }
        if request.method != "POST" || !device::same_page(request, listener) {
            drain_content_length(body, request, self.settings.max_request_bytes);
            return HttpResponse::json(403, json!({"error": "Open the link again."}));
        }
        let payload = match self.write_payload(request, body) { Ok(payload) => payload, Err(refused) => return refused };
        let code = payload["code"].as_str().unwrap_or("");
        // In a browser of the owner's he would be the owner still, and the link spent.
        if self.authority.valid_owner_session(&cookie_value(request.header("cookie"), "fleet_owner"))
            || matches!(listener, ListenerKind::Tailnet | ListenerKind::TailnetTls) && matches!(self.lookup_device(addr), Some(DeviceMatch::Verified(_)))
        {
            return HttpResponse::json(409, json!({"error": "This browser is the owner's. Open the link in the browser of the person it is for: it still works."}));
        }
        // Only somebody who may come in now spends his link.
        let came = Listed::standing(self.people_now().as_ref()).into_iter().find_map(|one| Some((self.authority.come_in(code, &one.id)?, one)));
        let Some((cookie, person)) = came else { return HttpResponse::json(403, json!({"error": "This link does not work any more. Ask for a new one."})) };
        if self.authority.record_console_write(COME, 200, &format!("person {}", person.id)).is_err() {
            return HttpResponse::json(503, json!({"error": "Could not record it, so nobody came in. Ask for a new link."}));
        }
        HttpResponse { extra_headers: format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie, listener)), ..HttpResponse::json(200, json!({"ok": true})) }
    }

    fn leave<S: Read>(&self, request: &HttpRequest, body: &mut S, listener: ListenerKind) -> HttpResponse {
        drain_content_length(body, request, self.settings.max_request_bytes);
        if !device::same_page(request, listener) { return HttpResponse::json(403, json!({"error": "Reload the page first."})); }
        if self.authority.sign_out_device(&cookie_value(request.header("cookie"), COOKIE)).is_none() { return HttpResponse::json(503, json!({"error": "It is not known whether you left. Try again."})); }
        HttpResponse { extra_headers: format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie("", 0), listener)), ..HttpResponse::json(200, json!({"ok": true})) }
    }

    /// The owner's press: a new link for the person whose `line` stands on the list.
    pub(super) fn new_link(&self, line: &str) -> HttpResponse {
        let Some(person) = Listed::read(line).and_then(|asked| Listed::standing(self.people_now().as_ref()).into_iter().find(|one| one.id == asked.id)) else {
            return HttpResponse::json(409, json!({"error": "That line changed or is over. Look here again. No link was made.", "code": "stale"}));
        };
        let Some(code) = self.authority.link_for(&person.id) else { return HttpResponse::json(503, json!({"error": "No link was made: it could not be saved."})) };
        let here = format!("http://{}:{}", if self.settings.host_name.is_empty() { &self.settings.bind_host } else { &self.settings.host_name }, self.settings.port);
        let away = self.hub_https_base().or_else(|| match (&self.tailnet, self.settings.lan_name.as_str()) {
            (Some(_), _) if !self.tailnet_name().is_empty() => Some(format!("http://{}:{}", self.tailnet_name(), self.settings.port)),
            (_, lan) if !lan.is_empty() => Some(format!("http://{lan}:{}", self.settings.port)),
            _ => None,
        });
        let at = |base: &str| format!("{base}{COME}#{code}");
        let ways: Vec<Value> = away.iter().map(|away| ("From another device", away)).chain([("On this computer", &here)]).map(|(from, base)| json!([from, at(base)])).collect();
        HttpResponse::json(200, json!({"ok": true, "said": format!("This lets {} in once, within a day. Send it to nobody else.", person.name), "copy": ways}))
    }
}

/// His browser's cookie. Another program's link may open the page, as on the owner's own device.
pub(crate) fn cookie(token: &str, max_age_s: u64) -> String { format!("{COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_s}") }

/// The binding of a person's browser in the table of sessions.
pub(crate) fn binding(person: &str) -> String { format!("{PERSON}{person}") }
