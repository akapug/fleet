use super::*;
use crate::linked::{buttons, Linked, Signed, BACK, OUT, START, STARTED, START_S};
use crate::people::Listed;
use crate::render::{bare_shell, esc};
use serde_json::json;

const SIGNED_IN: &str = "fleet_owner";
const NOT_YOURS: &str = "You are signed in with your project's site. This is not yours to see or to change.";
const CSS: &str = "main.v{max-width:34rem;margin:0 auto;padding:24px 16px;display:flex;flex-direction:column;gap:12px}.v h1{font-size:var(--t-lg);margin:0}.v p{margin:0}.v small{color:var(--mut)}\
.v a,.v button{align-self:flex-start;display:inline-block;font:inherit;padding:10px 16px;color:var(--accent);background:none;border:1px solid;border-radius:9px;text-decoration:none}";

fn page(status: u16, title: &str, body: &str) -> HttpResponse {
    HttpResponse {
        status, content_type: "text/html; charset=utf-8".into(), extra_headers: String::new(), head_only: false,
        body: bare_shell(title, CSS, "", &format!(r#"<main class="v"><h1>{}</h1>{body}</main>"#, esc(title))).into_bytes(),
    }
}

fn role_word(role: fleetd_room::people::Role) -> &'static str {
    use fleetd_room::people::Role;
    match role { Role::Owner => "owner", Role::Admin => "admin", Role::Member => "member", Role::Viewer => "viewer" }
}

fn see_other(to: &str) -> HttpResponse {
    HttpResponse { status: 303, content_type: "text/plain; charset=utf-8".into(), body: b"Go on.\n".to_vec(), extra_headers: format!("Location: {to}\r\n"), head_only: false }
}

pub(super) fn sign_out() -> String { format!(r#"<form method="post" action="{OUT}"><button>Sign out</button></form>"#) }

/// Before the hash of his sign-in, where the page of somebody on the owner's list is this browser's (http/visitor.rs): it ends with it.
const BOUND: &str = "linked\0";

pub(super) fn is_linked(binding: &str) -> bool { binding.starts_with(BOUND) }

impl Console {
    /// The address this computer is recorded with at a site: what the owner's devices open where that is https, else this
    /// computer's own, which only a browser on it reaches.
    fn sign_in_base(&self) -> String { self.hub_https_base().unwrap_or_else(|| format!("http://127.0.0.1:{}", self.settings.port)) }

    pub(super) fn sign_in_address(&self) -> String { format!("{}{BACK}", self.sign_in_base()) }

    /// The owner's press that puts somebody on his list, with the GitHub name he typed told by the site as an account; None for a
    /// press that names none.
    pub(super) fn with_account(&self, path: &str, fields: &Map<String, Value>) -> Option<Result<Value, String>> {
        let word = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or("").trim();
        if path != crate::guards_page::ROUTE || word("id") != crate::people::ADD || word("github").is_empty() { return None; }
        let Some(linked) = self.authority.linked() else { return Some(Err("No site signs people in here. Nothing was set.".into())) };
        Some(linked.account_of(word("site"), word("github").trim_start_matches('@'), &self.sign_in_address()).map(|account| {
            let mut fields = fields.clone();
            fields.insert("account".to_owned(), account.into());
            Value::Object(fields)
        }))
    }

    /// The way in for people of a linked project, beside the owner's own; empty while he let nobody in.
    pub(super) fn linked_card(&self) -> String {
        let homes = self.authority.linked().map(Linked::homes).unwrap_or_default();
        if homes.is_empty() { return String::new(); }
        format!(r#"<section class="signin compact" id="linked-sign-in"><p>{}</p></section>"#, buttons(&homes))
    }

    /// The answer to a person of a linked project, and to who asks for its three addresses. None: not one of these, go on.
    /// `admitted`: whether this peer may read here at all. One who may not gets the way in and no other page, over https alone.
    pub(super) fn linked_door<S: Read>(&self, request: &HttpRequest, stream: &mut S, listener: ListenerKind, port: u16, peer: IpAddr, admitted: bool) -> Option<Dispatch> {
        let linked = self.authority.linked()?;
        let path = request.target.split('?').next().unwrap_or("");
        let cookie = |name: &str| cookie_value(request.header("cookie"), name);
        let token = cookie(SIGNED_IN);
        let (holds, address) = (linked.holds(&token), matches!(path, START | BACK | OUT));
        if !holds && !address && (admitted || path != "/") { return None; }
        if !admitted && !(listener == ListenerKind::TailnetTls && request.header("host").is_some_and(|host| self.names_this_door(host, listener, port))) { return None; }
        let homes = if holds { Vec::new() } else { linked.homes() };
        if !holds && homes.is_empty() { return None; }
        let leaves = path == OUT && request.method == "POST";
        let signed = if holds && !leaves { linked.signed(&token) } else { Ok(None) };
        if let (Ok(Some(who)), false, Some(target)) = (&signed, address, parse_target(&request.target)) {
            if let Some(one) = self.tied(who) {
                return Some(self.listed_door(one.at(&format!("{BOUND}{}", fleetd_infra::crypto::sha256_hex(token.as_bytes()))), &target, request, stream, listener, peer));
            }
        }
        drain_content_length(stream, request, self.settings.max_request_bytes);
        let reads = matches!(request.method.as_str(), "GET" | "HEAD");
        let clear = |name: &str, at: &str| format!("Set-Cookie: {}\r\n", cookie_for_listener(&format!("{name}=; HttpOnly; SameSite=Lax; Path={at}; Max-Age=0"), listener));
        let mut answer = match path {
            // It asks nobody, so he gets out while the site is silent too. A page of another site does not send this cookie along.
            _ if leaves => {
                let mut out = see_other("/");
                if holds && request.header("sec-fetch-site").is_none_or(|site| site == "same-origin") {
                    linked.sign_out(&token);
                    out.extra_headers.push_str(&clear(SIGNED_IN, "/"));
                }
                out
            }
            _ if holds => match signed {
                Err(Unanswered) if reads => page(503, "Your project's site does not answer", &format!("<p>It keeps your sign-in, so nobody is signed in here now. Try again in a moment.</p>{}", sign_out())),
                Err(Unanswered) => HttpResponse::json(503, json!({"error": "The place that keeps your sign-in does not answer, so nobody is signed in here now. Try again in a moment.", "code": "sign_in_unanswered"})),
                Ok(None) => {
                    let mut out = if reads { see_other("/") } else { HttpResponse::json(403, json!({"error": "Your sign-in has ended. Sign in again."})) };
                    out.extra_headers.push_str(&clear(SIGNED_IN, "/"));
                    out
                }
                Ok(Some(_)) if !reads => HttpResponse::json(403, json!({"error": NOT_YOURS, "code": "not_the_owners_page"})),
                Ok(Some(_)) if matches!(path, START | BACK) => see_other("/"),
                Ok(Some(who)) if path == "/" => self.linked_home(&who),
                Ok(Some(_)) => page(403, "This page is not open to you", &format!(r#"<p>{NOT_YOURS}</p><a href="/">Your page</a>"#)),
            },
            OUT | START | BACK if !reads => HttpResponse::plain(405, "method not allowed"),
            OUT => see_other("/"),
            START => self.linked_start(linked, &homes, request, listener, &token),
            BACK => {
                let mut out = self.linked_back(linked, request, listener, &token, &cookie(STARTED));
                out.extra_headers.push_str(&clear(STARTED, START));
                out
            }
            _ => page(200, "Sign in to this Fleet", &format!("<p>{}</p><p><small>For members of a project here. The owner signs in on a device of their own.</small></p>", buttons(&homes))),
        };
        answer.head_only = request.method == "HEAD";
        Some(Dispatch::Response(answer))
    }

    /// Him on the owner's list of people, by the account a line there names: that one person, with the id, the marks, the rooms and
    /// the rights of the line. Asked at each request, and only of an answer the site stands by now.
    fn tied(&self, who: &Signed) -> Option<Listed> {
        let account = who.account.as_deref()?;
        Listed::standing(self.people_now().as_ref()).into_iter().find(|one| one.account == account)
    }

    /// One browser has one person: neither the owner's sign-in there nor that of whoever came by a link of his is laid over.
    fn somebody_sits_here(&self, request: &HttpRequest, token: &str) -> Option<HttpResponse> {
        if let Some(one) = self.by_link(request) {
            return Some(page(409, "Somebody is signed in here already", &format!(r#"<p>This browser is {}'s here, by a link of the owner's. Press Leave on that page first.</p><a href="/">Back</a>"#, esc(&one.name))));
        }
        self.authority.owner_session(token).then(|| page(409, "Somebody is signed in here already", r#"<p>This browser is signed in as the owner of this Fleet. Sign out first, under Settings.</p><a href="/">Back</a>"#))
    }

    fn linked_start(&self, linked: &Linked, homes: &[String], request: &HttpRequest, listener: ListenerKind, token: &str) -> HttpResponse {
        if let Some(refused) = self.somebody_sits_here(request, token) { return refused; }
        // The browser starts where it will come back to, or it would come back without what it holds.
        let base = self.sign_in_base();
        let here = base.split_once("://").is_some_and(|(_, host)| request.header("host").is_some_and(|h| h.eq_ignore_ascii_case(host)));
        let secure = base.starts_with("https");
        if secure != (listener == ListenerKind::TailnetTls) || !here {
            if secure || listener == ListenerKind::Loopback { return see_other(&format!("{base}{}", request.target)); }
            return page(404, "Not from this device", "<p>This console signs people of a project in only on the computer it runs on. Its owner can switch on HTTPS to let others in.</p>");
        }
        let asked = parse_target(&request.target).and_then(|target| target.query.get("at").and_then(Value::as_str).map(str::to_owned));
        let Some(home) = asked.map_or(homes.first(), |asked| homes.iter().find(|home| **home == asked)) else {
            return page(404, "Nobody signs in here with that site", r#"<a href="/">Back</a>"#);
        };
        match linked.begin(home, &self.sign_in_address()) {
            Err(why) => page(503, "Not signed in", &format!(r#"<p>{}</p><a href="/">Back</a>"#, esc(why))),
            Ok((to, held)) => {
                let mut out = see_other(&to);
                out.extra_headers.push_str(&format!("Set-Cookie: {}\r\n", cookie_for_listener(&format!("{STARTED}={held}; HttpOnly; SameSite=Lax; Path={START}; Max-Age={START_S}"), listener)));
                out
            }
        }
    }

    fn linked_back(&self, linked: &Linked, request: &HttpRequest, listener: ListenerKind, token: &str, started: &str) -> HttpResponse {
        if let Some(refused) = self.somebody_sits_here(request, token) { return refused; }
        let query = parse_target(&request.target).map(|target| target.query).unwrap_or_default();
        let word = |key: &str| query.get(key).and_then(Value::as_str).unwrap_or("");
        match linked.finish(started, word("state"), word("code"), &self.sign_in_address()) {
            Err((status, why)) => page(status, "Not signed in", &format!(r#"<p>{}</p><a href="/">Start again</a>"#, esc(why))),
            Ok((cookie, id)) => {
                // As the owner's own sign-in: what cannot be written down is not given out.
                if self.authority.record_console_write(BACK, 200, &id).is_err() {
                    linked.sign_out(&cookie_value(Some(&cookie), SIGNED_IN));
                    return page(503, "Not signed in", r#"<p>This sign-in could not be written down, so nobody is signed in.</p><a href="/">Start again</a>"#);
                }
                let mut out = see_other("/");
                out.extra_headers.push_str(&format!("Set-Cookie: {}\r\n", cookie_for_listener(&cookie, listener)));
                out
            }
        }
    }

    /// His own page: who he is here and what he may do, as [may] says it.
    fn linked_home(&self, who: &Signed) -> HttpResponse {
        let people = &who.people;
        let zone = crate::render::display_zone(&self.settings);
        let personal = crate::activity_lanes::member_use::personal(&self.store.global_dir(), &zone);
        let name = people.first().map_or("", |person| person.name.as_str());
        let lines: String = people.iter().filter_map(|person| {
            let fleetd_room::people::By::Linked { project, .. } = &person.by else { return None };
            let can = |to| may(person, Right { to, of: Of::Project(project) });
            let says = if can(To::AskAgent) { "you may write and ask its agents for work" } else if can(To::Chat) { "you may write" } else { "you may read" };
            let usage = if can(To::Chat) { personal(&who.home, project, &person.id) } else { String::new() };
            Some(format!("<p><b>{}</b>: {}, {says}.</p>{usage}", esc(project), role_word(person.role)))
        }).collect();
        page(200, &format!("Hello {name}"), &format!("{lines}<p><small>The rooms of your project are not on this page yet.</small></p>{}", sign_out()))
    }
}

// danger: secret: a linked role, even owner there, must not reveal anyone else's totals here.
#[test]
fn member_usage_on_linked_home_is_personal() {
    use fleetd_room::people::{By, Role};
    let root = std::env::temp_dir().join(format!("linked-use-{}", std::process::id()));
    let state = root.join(".state");
    std::fs::create_dir_all(&state).unwrap();
    let console = Console::try_new(root.clone(), ConsoleSettings::default(), None, Arc::new(ReadOnly), Arc::new(ReadOnly)).unwrap().with_global_root(root.clone());
    let entry = |home, project, id, turns| json!([{"home":home,"project":project,"id":id,"name":"Same"}, [turns,0,1]]);
    let row = json!({"at":fleetd_infra::time::now_epoch(), "seats":[["seat","garden","anthropic",5,5]], "asked_by_member":{"seat":[
        entry("club.example", "garden", "mia", 17), entry("club.example", "garden", "leo", 28),
        entry("other.example", "garden", "mia", 39), entry("club.example", "plans", "mia", 49)
    ]}});
    std::fs::write(state.join(fleetd_bones::lanecap_sample::LEDGER), format!("{row}\n")).unwrap();
    let home = |id: &str, role| {
        let person = Person { id: id.into(), name: "Same".into(), role, by: By::Linked { project: "garden".into(), may_ask: None } };
        String::from_utf8(console.linked_home(&Signed { home: "club.example".into(), account: None, people: vec![person] }).body).unwrap()
    };
    let mia = home("mia", Role::Member);
    assert!(mia.contains("Last seven days</td><td>17</td>"));
    assert!(!["(leo)", ">39<", ">49<", "Not named", "club.example", "Fleet account"].iter().any(|s| mia.contains(s)));
    let leo = home("leo", Role::Owner);
    assert!(leo.contains("Last seven days</td><td>28</td>") && !leo.contains("(mia)"));
    assert!(!home("absent", Role::Member).contains("<table>"));
    assert!(!home("mia", Role::Viewer).contains("<table>"));
    std::fs::remove_dir_all(root).unwrap();
}
