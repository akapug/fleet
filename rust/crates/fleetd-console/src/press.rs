
use crate::pages_b2::{qenc, qv};
use crate::render::esc;
use serde_json::{Map, Value};

/// What every form carries: the script that sends it is asked for at the press, so a page nobody presses pays nothing for it.
const SEND: &str = "event.preventDefault();import('/console_press.js').then(m=>m.send(this,event.submitter),()=>this.querySelector('output').textContent='No answer from fleet. Try again.')";

/// The look of the forms, added to a page that holds one (crate::http).
pub(crate) const CSS: &str = include_str!("../assets/console_press.css");

/// The opening of one form: the route it posts to, its name on the page, and the fields that are not his to type.
pub(crate) fn form(route: &str, id: &str, fixed: &Value) -> String {
    format!(r#"<form class="press" data-press="{route}" data-write="{}" data-fixed="{}" onsubmit="{SEND}">"#, esc(id), esc(&fixed.to_string()))
}

/// Where the answer shows, and the form's end.
pub(crate) const END: &str = r#"<output role="status"></output></form>"#;

/// The console page that holds the form an old door address asked for; None for signing out, which stays the door's own.
pub(crate) fn moved(query: &Map<String, Value>) -> Option<String> {
    let (seat, setting, room) = (qv(query, "seat"), qv(query, "setting"), qv(query, "room"));
    if !setting.is_empty() { return Some(setting_href(setting, setting, "")); }
    if !seat.is_empty() {
        let mut to = format!("/seats?seat={}", qenc(seat));
        for key in ["action", "because", "until"] {
            let v = qv(query, key);
            if !v.is_empty() { to.push_str(&format!("&{key}={}", qenc(v))); }
        }
        return Some(to + "#act");
    }
    if !room.is_empty() { return Some(format!("/chat/{}", qenc(room))); }
    if query.contains_key("out") { return None; }
    Some(crate::owner_forms::href_of(query).unwrap_or_else(|| "/on-you".to_owned()))
}

/// The Settings page with one key's form open under it, the list left as he found it.
pub(crate) fn setting_href(key: &str, q: &str, page: &str) -> String {
    let page = if page.is_empty() { String::new() } else { format!("&page={}", qenc(page)) };
    format!("/settings?q={}{page}&setting={}#set", qenc(q), qenc(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_old_door_address_opens_the_page_that_holds_its_form() {
        let to = |q: Value| moved(q.as_object().unwrap());
        assert_eq!(to(json!({"setting": "away.x"})).as_deref(), Some("/settings?q=away.x&setting=away.x#set"));
        assert_eq!(to(json!({"seat": "seat-a", "action": "rest", "because": "a b"})).as_deref(), Some("/seats?seat=seat-a&action=rest&because=a%20b#act"));
        assert_eq!(to(json!({"room": "alpha", "row": "1"})).as_deref(), Some("/chat/alpha"));
        assert_eq!(to(json!({})).as_deref(), Some("/on-you"));
        assert_eq!(to(json!({"cap": "seat-a"})).as_deref(), Some("/capacity?tab=seats&cap=seat-a#form"));
        assert_eq!(to(json!({"project": "p", "team_v": "4"})).as_deref(), Some("/projects?project=p&team_v=4#form"));
        assert_eq!(to(json!({"out": "1"})), None, "his session is the door's own");
        assert_eq!(to(json!({"seat": "//evil.test/?x"})).as_deref(), Some("/seats?seat=%2F%2Fevil.test%2F%3Fx#act"));
    }

    #[test]
    fn a_form_escapes_what_it_carries() {
        let html = form("/api/owner/seat", "a\"b", &json!({"seat": "x\"><script>"}));
        assert!(!html.contains("<script>") && html.contains("&quot;"), "{html}");
    }
}
