use super::*;
use crate::render::esc;
use crate::people::{Listed, KEY};
use serde_json::json;

const CLOSED: &str = "This page is not open to you.";
/// Its answer is awaited here, for his page has no other script that knows it.
const LEAVE: &str = r#"<button type="button" onclick="fetch('/api/visitor/leave',{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'}).then(r=>r.ok?location.replace('/'):this.textContent='Try again')">Leave</button>"#;

impl Console {
    /// Whether the owner let anybody in: read when it is asked, so the first person needs no restart. It opens nothing itself.
    pub(super) fn has_visitors(&self) -> bool {
        let read = crate::backing::read_cached_bounded_bytes(&self.store.global_path("settings.json"), self.settings.max_json_document_bytes);
        read.ok().filter(|bytes| bytes.windows(KEY.len()).any(|at| at == KEY.as_bytes()))
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|all| match &all[KEY] { Value::Array(lines) => !lines.is_empty(), other => !other.is_null() })
    }

    /// The key his page sends back with a message: his alone, and nothing of the owner's page token can be read from it.
    fn visitor_key(&self, who: &Listed) -> String {
        fleetd_infra::crypto::sha256_hex(format!("fleet-console/visitor/v1\0{}\0{}", self.write_token, who.binding).as_bytes())
    }

    /// Everything he reaches.
    pub(super) fn answer_visitor<S: Read>(&self, who: &Listed, target: &Target, request: &HttpRequest, stream: &mut S, listener: ListenerKind) -> Dispatch {
        let closed = |stream: &mut S, why: &str| {
            drain_content_length(stream, request, self.settings.max_request_bytes);
            Dispatch::Response(if request.method == "POST" { HttpResponse::json(403, json!({"error": why})) } else { HttpResponse::plain(403, why) })
        };
        let Some(chat) = self.chat.as_deref() else { return closed(stream, CLOSED) };
        if let Some(why) = chat.name_taken(&who.name) { return closed(stream, why); }
        let head_only = request.method == "HEAD";
        if request.method == "POST" {
            if !device::same_page(request, listener) || !token_equal(request.header("x-fleet-page").unwrap_or(""), &self.visitor_key(who)) {
                return closed(stream, "Reload the page, then send it again.");
            }
            // Where the owner's own page may not press, nobody's does.
            if !self.settings.write_routes.contains(&target.path) { return closed(stream, CLOSED); }
            let payload = match self.write_payload(request, stream) { Ok(payload) => payload, Err(refused) => return Dispatch::Response(refused) };
            let Some(fields) = payload.as_object() else { return Dispatch::Response(HttpResponse::json(400, json!({"error": "the body is a JSON object"}))) };
            // The owner's held Chat page is read anew, as after a message of his own.
            let _invalidator = PostWriteInvalidator::new(Arc::clone(&self.cache), &target.path);
            let answer = match self.decisions.as_deref().filter(|_| target.path == post::VERDICT) {
                Some(cards) => Some(cards.person_answers(who, fields)),
                None => chat.listed_presses(who, &target.path, fields),
            }.unwrap_or_else(|| (403, json!({"error": CLOSED})));
            return Dispatch::Response(HttpResponse::json(answer.0, answer.1));
        }
        if !matches!(request.method.as_str(), "GET" | "HEAD") { return closed(stream, CLOSED); }
        if let Some((content_type, keep, bytes)) = asset(&target.path) {
            return Dispatch::Response(HttpResponse { status: 200, content_type: content_type.into(), body: bytes.to_vec(), extra_headers: keep.to_owned(), head_only });
        }
        // A picture is named by what is in it, which only a message that shows it tells.
        if let Some(Ok(Some((body, kind)))) = target.path.strip_prefix(crate::chat_image::PATH).map(|name| chat.picture(name)) {
            return Dispatch::Response(HttpResponse { status: 200, content_type: kind.into(), body, extra_headers: "X-Content-Type-Options: nosniff\r\n".into(), head_only });
        }
        let html = |status: u16, page: String| Dispatch::Response(HttpResponse { status, content_type: "text/html; charset=utf-8".into(), body: page.into_bytes(), extra_headers: String::new(), head_only });
        // Of the pages of a project its house rules alone, for whoever has a role in it.
        if target.path == "/projects" && crate::project_rules::asked(&target.query) && !target.query.contains_key("format") {
            let project = target.query.get("project").and_then(Value::as_str).unwrap_or_default();
            let press = who.writes && self.settings.write_routes.contains(post::PROJECTS_RULE);
            let main = chat.house_rules(&chat.eyes_of_listed(who), project, press);
            return match main.and_then(|main| self.person_page(who, "projects", &main)) { Some(page) => html(200, page), None => closed(stream, CLOSED) };
        }
        let room = match target.path.as_str() { "/" | "/chat" => Some(""), path => path.strip_prefix("/chat/").filter(|room| !room.is_empty()) };
        // The page alone: its facts as JSON hold more than it draws.
        let (Some(room), false) = (room, target.query.contains_key("format")) else { return closed(stream, CLOSED) };
        let by = chat.eyes_of_listed(who);
        if target.query.get("stream").and_then(Value::as_str) == Some("1") {
            let Some(place) = chat.place(&by, room).filter(|place| !place.is_empty()) else { return closed(stream, CLOSED) };
            let max_events = target.query.get("max_events").and_then(Value::as_str).and_then(|n| n.parse().ok());
            return Dispatch::Sse { of: (place, None), head_only, max_events, call: None };
        }
        match self.visitor_page(chat, who, &by, room, target) {
            Some((status, page)) => html(status, page),
            None => closed(stream, CLOSED),
        }
    }

    /// The Chat page as it is for him, drawn anew for each request and held nowhere. A room that is not his, or not there, is refused
    /// on it: there his browser forgets a room it opened last (console_chat.js), and he has his list.
    fn visitor_page(&self, chat: &ChatPage, who: &Listed, by: &Eyes, room: &str, target: &Target) -> Option<(u16, String)> {
        let mut query = target.query.clone();
        query.insert("his".into(), "1".into());
        let (_, data) = chat.read_as(by, room, &query, &self.settings);
        let Value::Object(mut facts) = data else { return None };
        let status = if facts.contains_key("missing") { facts.insert("let_in".into(), Value::Bool(false)); 403 } else { 200 };
        chat.controls(&mut facts, &self.settings, by);
        self.add_agents(&mut facts, by);
        if let (Some(rules), Some(Value::Object(open))) = (chat.rules_at(by, who, room), facts.get_mut("room")) { open.insert("rules".into(), json!(rules)); }
        // What his projects ask stands over the room, folded where he reads one.
        let asked = self.decisions.as_deref().map_or_else(String::new, |cards| cards.person_cards(who, room.is_empty()));
        let main = asked + &crate::chat::draw(&Value::Object(facts));
        Some((status, self.person_page(who, "chat", &main)?))
    }

    /// The frame of every page of his, with who he is on it.
    fn person_page(&self, who: &Listed, key: &str, main: &str) -> Option<String> {
        let (page, chat) = (page_by_key(key)?, key == "chat");
        let end = if who.until.is_empty() { String::new() } else { format!(", until {}", crate::people::end_of(who)) };
        let stands = if who.grants.is_empty() { format!("a visitor{end}") } else { format!("{}{end}", who.says()) };
        // Who came by the network leaves by it.
        let leave = if who.binding == link::binding(&who.id) { LEAVE.to_owned() } else if linked_door::is_linked(&who.binding) { linked_door::sign_out() } else { String::new() };
        let bar = format!(r#"<b>{}</b> <small>{}</small>{leave}"#, esc(&who.name), esc(&stands));
        let html = crate::render::person_shell(&self.settings, page, &(assets::style(page, Some(main), chat, false, true) + &assets::PERSON_STYLE), &assets::script(if chat { &PERSON_SCRIPT } else { &SHELL_SCRIPT }, page, Some(main)), &if who.writes { self.visitor_key(who) } else { String::new() }, &bar, main);
        let home = self.store.user_home();
        Some(crate::home_path::drawn(html, home.as_deref().and_then(crate::home_path::login), true))
    }
}
