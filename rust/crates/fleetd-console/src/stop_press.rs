
use crate::decisions::DecisionStore;
use crate::owner_writes::{e400, trim_s, WriteRes};
use crate::owner_writes_shared::{ask_seat_verb, said_refused};
use crate::owner_writes_b2::{set_aside_word, valid_name_word};
use crate::pages_b2::qenc;
use crate::press::{form, END};
use crate::render::esc;
use fleetd_seats::fleetdrain as fd;
use fleetd_seats::wake::{read::rest_record, rest, Reader};
use serde_json::{json, Map, Value};

const ROUTE: &str = "/api/owner/agents";
/// Where the buttons go on a page; crate::http puts them there for the signed-in owner only.
pub(crate) const HERE: &str = "<!--stop-press-->";

/// Whom a press means: every agent, a project's, or one.
#[derive(Clone, Copy)]
pub(crate) enum Whom<'a> { All, Project(&'a str), Seat(&'a str) }

impl<'a> Whom<'a> {
    /// The one `fields` names; Err when it names none, more than one, or none that reads.
    fn of(fields: &'a Map<String, Value>) -> Result<Self, (u16, Value)> {
        let named = |key: &str| fields.get(key).map(|v| v.as_str().map(str::trim).filter(|v| valid_name_word(v)).ok_or_else(|| e400(&format!("{key} is a name")))).transpose();
        match (named("seat")?, named("project")?, fields.get("all") == Some(&json!(true))) {
            (Some(seat), None, false) => Ok(Self::Seat(seat)),
            (None, Some(project), false) => Ok(Self::Project(project)),
            (None, None, true) => Ok(Self::All),
            _ => Err(e400("name one agent or one project, or say all")),
        }
    }
    /// "2 agents of kettles", of the whole fleet "2 agents", of one its name.
    fn said(self, n: usize) -> String {
        let agents = format!("{n} agent{}", if n == 1 { "" } else { "s" });
        match self { Self::All => agents, Self::Project(p) => format!("{agents} of {p}"), Self::Seat(s) => s.to_owned() }
    }
}

/// How the agents of one project, or of the fleet, stand.
#[derive(Default)]
struct Stand { at_work: usize, resting: usize, stopped: usize }

/// The rest that holds this agent now.
fn holds(store: &DecisionStore, seat: &str, now: f64) -> Option<rest::RestRecord> {
    match rest_record(store.global_dir(), seat) {
        Reader::Read(r) if !rest::over(&r, now) => Some(r),
        _ => None,
    }
}

/// None: no such project or agent here.
fn stand(store: &DecisionStore, whom: Whom<'_>, book: &[fd::Member]) -> Result<Option<Stand>, String> {
    let records = crate::project_lead::records(store)?;
    let seats = match whom {
        Whom::All => records.keys().cloned().collect(),
        Whom::Seat(seat) if records.contains_key(seat) => vec![seat.to_owned()],
        Whom::Seat(_) => return Ok(None),
        Whom::Project(project) => match fleetd_seats::team::agents_of(store.global_dir(), project, &records)? { Some((_, seats)) => seats, None => return Ok(None) },
    };
    let now = fleetd_infra::time::now_epoch();
    let mut stand = Stand::default();
    // Whom `fleet stop` leaves out as retired: by the register's record, which an old seat folder has too, or archived.
    let retired = |seat: &String| records.get(seat).and_then(|r| r.get("retired")) == Some(&json!(true)) || set_aside_word(store.global_dir(), store.state_root(), seat).is_some();
    for seat in seats.iter().filter(|s| !retired(s)) {
        let held = holds(store, seat, now);
        // One that a person started by hand since is not stopped, whatever the book says; one whose earlier rest still
        // holds stays at rest, while a failed start (`held`) or an expired earlier timed rest stays stopped.
        let ours = book.iter().any(|m| {
            m.seat == *seat
                && (!m.was_resting || m.rest_until_before.is_some_and(|until| until <= now))
                && (held.as_ref().is_some_and(|r| m.rest_at == Some(r.at))
                    || (held.is_none() && m.wake.as_deref() == Some("held")))
        });
        *if ours { &mut stand.stopped }
            else if held.is_some_and(|r| !rest::answers_only(&r)) { &mut stand.resting }
            else { &mut stand.at_work } += 1;
    }
    Ok(Some(stand))
}

/// The buttons on `page` ("projects" or "seats"). The first press opens this address with `asked`, so the count beside the
/// second is of that moment and a page nobody presses on reads the stop book alone.
pub(crate) fn draw(store: &DecisionStore, page: &str, whom: Whom<'_>, asked: bool) -> String {
    let (book, unread) = match fd::read_stop(store.global_dir()) {
        Reader::Read(book) => (fd::stopped(&book).cloned().collect(), false),
        Reader::Absent => (Vec::new(), false),
        Reader::Unknown(_) => (Vec::new(), true),
    };
    let back = address(page, whom);
    let stand = if asked || !matches!(whom, Whom::All) || !book.is_empty() {
        match stand(store, whom, &book) {
            Ok(Some(stand)) => stand,
            Ok(None) => return String::new(),
            Err(why) => return format!(r#"<p class="sub">Who could be stopped here did not read ({}).</p>"#, esc(&why)),
        }
    } else { Stand { at_work: 1, ..Stand::default() } };
    let open = |action: &str| {
        let mut fixed = json!({"action": action, "page": page});
        match whom { Whom::Project(p) => fixed["project"] = json!(p), Whom::Seat(s) => fixed["seat"] = json!(s), Whom::All => fixed["all"] = json!(true) }
        form(ROUTE, &format!("agents-{action}"), &fixed)
    };
    let mut out = String::new();
    if unread { out.push_str(r#"<p class="sub">Which agents are stopped did not read. A new stop still works.</p>"#); }
    if stand.stopped > 0 {
        let (who, they) = (esc(&whom.said(stand.stopped)), if stand.stopped == 1 { ("is", "it goes", "it") } else { ("are", "they go", "them") });
        out.push_str(&format!(r#"{}<p>{who} {} stopped. Once started, {} on where the stop cut in.</p><button data-busy="Starting…">Start {} again</button>{END}"#, open("start"), they.0, they.1, they.2));
    }
    if asked && stand.at_work > 0 {
        let who = esc(&whom.said(stand.at_work));
        let (them, their, they) = if matches!(whom, Whom::Seat(_)) { ("it", "its", "it") } else { ("them", "their", "they") };
        let rests = if stand.resting > 0 { format!(" {} at rest already and will rest on.", if stand.resting == 1 { "1 more is".to_owned() } else { format!("{} more are", stand.resting) }) } else { String::new() };
        out.push_str(&format!(r#"<div class="asked-form">{}<h2>Stop {who}?</h2><p>What runs of {them} ends now, also in the middle of a turn, with {their} helpers and the commands {they} started, and nothing wakes {them} until you start {them} again.{rests}</p><button class="risky" data-busy="Stopping…">Stop {who}</button><a class="pill" href="{}">Cancel</a>{END}</div>"#, open("stop"), esc(&back)));
    } else if asked && stand.stopped == 0 {
        out.push_str(if matches!(whom, Whom::Seat(_)) { r#"<p class="sub">It is at rest or set aside, so there is nothing to stop.</p>"# } else { r#"<p class="sub">No agent here is at work, so there is nothing to stop.</p>"# });
    } else if stand.at_work > 0 {
        let word = match (whom, page) {
            (Whom::All, _) => "Stop all agents".to_owned(),
            (Whom::Seat(_), _) => "Stop this agent".to_owned(),
            (Whom::Project(_), "projects") => "Stop all agents of this project".to_owned(),
            (Whom::Project(p), _) => format!("Stop all agents of {p}"),
        };
        if matches!(whom, Whom::Seat(_)) { out.push_str(r#"<p class="sub">Rest leaves its program open and you can still talk to it; Stop ends the program too, with its helpers and the commands it started, until you start it again.</p>"#); }
        out.push_str(&format!(r#"<a class="pill bad" href="{}{}stop=1#stop">{}</a>"#, esc(&back), if back.contains('?') { "&amp;" } else { "?" }, esc(&word)));
    }
    if out.is_empty() { out } else { format!(r#"<div id="stop">{out}</div>"#) }
}

/// The address of `page` without the question.
fn address(page: &str, whom: Whom<'_>) -> String {
    let base = if page == "projects" { "/projects" } else { "/seats" };
    match whom { Whom::All => base.to_owned(), Whom::Project(p) => format!("{base}?project={}", qenc(p)), Whom::Seat(s) => format!("/seats?seat={}", qenc(s)) }
}

/// The press. It names one agent or one project, or says "all": a name left out is never all.
pub(crate) fn post(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let action = trim_s(payload.get("action"));
    if !matches!(action, "stop" | "start") { return Err(e400("action is stop or start")); }
    let whom = Whom::of(payload)?;
    let mut words = vec!["fleet", action];
    match whom { Whom::Project(p) => words.extend(["--project", p]), Whom::Seat(s) => words.push(s), Whom::All => words.push("--all") }
    if action == "stop" { words.extend(["--because", "pressed on the console"]); }
    let (rc, said) = ask_seat_verb(store, &words, "Not done")?;
    let told = told(action, whom, rc, &said);
    match told {
        Ok(told) => Ok(json!({"ok": true, "said": told, "at": address(trim_s(payload.get("page")), whom)})),
        Err((not_done, why)) => Err(said_refused(store, &words, (&not_done, false), &why)),
    }
}

/// The answer for the page, from the verb's own: one line an agent, "NAME: what became of it". Err: how far it came, and why not further.
fn told(action: &str, whom: Whom<'_>, rc: i64, said: &str) -> Result<String, (String, String)> {
    let own = format!("fleet {action}: ");
    let lines: Vec<(&str, &str)> = said.lines().filter(|l| !l.starts_with(&own)).filter_map(|l| l.split_once(": ")).collect();
    let (done_word, did) = if action == "stop" { (fd::STOPPED_IN, "stopped") } else { (fd::STARTED, "started") };
    let done = lines.iter().filter(|(_, l)| l.starts_with(done_word)).count();
    let one = match whom { Whom::Seat(s) => Some(s), _ => None };
    let is = |n: usize| if n == 1 || one.is_some() { "is" } else { "are" };
    let far = format!("{} {} {did}.", whom.said(done), is(done));
    if rc != 0 {
        let not: Vec<_> = lines.iter().filter_map(|(seat, l)| Some((seat, l.split_once("could not be ")?.1.split_once(": ")?.1))).collect();
        let Some((seat, why)) = not.first() else { return Err(("Not done".to_owned(), said.to_owned())) };
        let more = if not.len() > 1 { format!(" and {} more", not.len() - 1) } else { String::new() };
        return Err((format!("{}{seat}{more} could not be {did}", if done > 0 { far + " " } else { String::new() }), (*why).to_owned()));
    }
    if let Some(open) = said.lines().find(|l| l.starts_with(&own)) {
        return Ok(if let Some(one) = one {
            if open.contains("this answer was due") { format!("{one} is being {did}, and had not finished when this answer was due. Look here again in a minute.") }
            else { format!("{one} was not stopped, so it was not started.") }
        } else if open.contains("this answer was due") { format!("They are being {did}, and not every one had finished when this answer was due. Look here again in a minute.") }
            else { "Nobody here was stopped, so nobody was started.".to_owned() });
    }
    if let Some(one) = one.filter(|_| done == 0) {
        return Ok(if action == "stop" { format!("Nothing of {one} was running. It is held until you start it.") } else { format!("{one} did not run before the stop, so it was not started.") });
    }
    let rest = lines.len() - done;
    Ok(match (done, rest) {
        (0, _) if action == "stop" => "Nothing of them was running. They are held until you start them.".to_owned(),
        (0, _) => "None of them ran before the stop, so none was started.".to_owned(),
        (_, 0) => far,
        (_, n) if action == "stop" => format!("{far} Of {} more nothing was running.", n),
        (_, n) => format!("{far} {n} more did not run before the stop, and {} not started.", if n == 1 { "was" } else { "were" }),
    })
}

#[cfg(test)]
mod tests {
    use super::{told, Whom};

    #[test]
    fn the_answer_counts_what_was_done_and_names_who_was_not() {
        let (all, kettles, bert) = (Whom::All, Whom::Project("kettles"), Whom::Seat("bert"));
        for (action, line, says) in [("stop", "bert: stopped in 3 s", "bert is stopped."), ("stop", "bert: was at rest", "Nothing of bert was running. It is held until you start it."),
            ("start", "bert: started", "bert is started."), ("start", "fleet start: none of those is stopped", "bert was not stopped, so it was not started."),
            ("start", "bert: was not running before the stop; its hold ended", "bert did not run before the stop, so it was not started.")] {
            assert_eq!(told(action, bert, 0, line).unwrap(), says);
        }
        assert_eq!(told("stop", bert, 1, "bert: could not be stopped: its hold was not written (x), so it was not cut").unwrap_err().0, "bert could not be stopped");
        let two = "bert: stopped in 3 s\ncarl: stopped in 1 s";
        assert_eq!(told("stop", kettles, 0, two).unwrap(), "2 agents of kettles are stopped.");
        assert_eq!(told("stop", all, 0, "bert: stopped in 3 s\ncarl: was at rest").unwrap(), "1 agent is stopped. Of 1 more nothing was running.");
        assert_eq!(told("start", kettles, 0, "bert: started\ncarl: was at rest before the stop, and rests still").unwrap(), "1 agent of kettles is started. 1 more did not run before the stop, and was not started.");
        assert_eq!(told("start", all, 0, "fleet start: nobody is stopped").unwrap(), "Nobody here was stopped, so nobody was started.");
        let (far, why) = told("stop", kettles, 1, "bert: stopped in 3 s\ncarl: could not be stopped: its hold was not written (x), so it was not cut").unwrap_err();
        assert_eq!((far.as_str(), why.as_str()), ("1 agent of kettles is stopped. carl could not be stopped", "its hold was not written (x), so it was not cut"));
        let whole = "fleet stop: the register did not read (x); nothing was stopped";
        assert_eq!(told("stop", all, 1, whole).unwrap_err(), ("Not done".to_owned(), whole.to_owned()));
        assert!(told("stop", all, 0, "fleet stop: 9 agent(s) are being stopped and this answer was due before the last one ended").unwrap().contains("being stopped"));
    }
}
