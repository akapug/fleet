
use crate::pages_b2::qenc;
use crate::sensors::one_line;
use crate::render::{ago_words, esc};
use serde_json::Value;
use std::fmt::Write as _;

/// Who the page is drawn for: whether its acts are his to press ([`in_place`]), and whether he may write a message.
#[derive(Clone, Copy)]
pub struct Hand<'a> {
    pub door: Option<&'a str>,
    pub can_dm: bool,
    /// Whether the message may carry a picture.
    pub can_picture: bool,
    /// Whether he is signed in, or looks through a window he approved: only then are words and tasks drawn.
    pub signed_in: bool,
    /// Which buttons a signed-in reader lacks here, why, and what to do.
    pub missing: Option<&'a str>,
    pub press: bool,
}

/// The button that adds a picture to the message beside it (assets/console_box.js): on a phone it opens the camera roll.
pub(crate) const PICTURE: &str = r#" <button type="button" class="button" data-picture onclick="hold(this,'/console_box.js','pick')">Picture</button>"#;

/// One agent as the Now tab and its own page show it.
pub(crate) struct Line<'a> {
    pub seat: &'a str,
    pub face: &'a str,
    pub state: &'a str,
    pub record: &'a Value,
    /// Why it needs him, when it does.
    pub stuck: Option<String>,
    /// The word its row says for its state (AgentRow::word).
    pub word: &'a str,
    /// For a seat on another computer, the computer it runs on and when it was last heard from; empty for every other.
    pub heard: String,
    /// For a seat at a rest for pace, what it does until when, drawn in place of its state word; empty for every other.
    pub rest: String,
    /// The work under way, or why none is named; the flag says which.
    pub doing: (String, bool),
    pub said: &'a Value,
    pub helpers: String,
    /// Its free places and why they stand free, where they read beside these helpers ([`places`]).
    pub places: Option<Places>,
    /// The model its record names; empty when none is read.
    pub model: &'a str,
    pub last: String,
}

/// An agent's helpers in words, as the signed-in reader has them: "5 of 8 helpers", "1 helper", "helpers not read".
pub(crate) fn helpers_said(numbers: &str) -> String {
    if numbers == "not read" { return "helpers not read".into(); }
    if let Some((run, limit)) = numbers.split_once(", over the limit of ") { return format!("{run} helper{}, over the limit of {limit}", if run == "1" { "" } else { "s" }); }
    format!("{numbers} helper{}", if numbers == "1" || numbers.ends_with("of 1") { "" } else { "s" })
}

/// Why an agent's helper places stand free, in words.
pub(crate) struct Places {
    /// The clause beside its helpers; empty where it did not read.
    pub said: String,
    /// Tasks wait, and the board asks it for more helpers.
    pub warn: bool,
    /// What stands after the clause: the places held back beside those free now, or what did not read.
    pub more: String,
}

/// `read` (fleetd-planner board.rs `free_places`) in words; it judges nothing itself. No account is named: its account is
/// "its account". `running`: the helpers the row beside it says; a board of another moment is not told beside them.
pub(crate) fn places(read: &Value, running: Option<u64>, now: f64, zone: &fleetd_infra::time::Zone) -> Option<Places> {
    if let Some(what) = read["unread"].as_str() { return Some(Places { said: String::new(), warn: false, more: format!("free places not read: {what} did not read") }); }
    if read["running"].as_u64() != running { return None; }
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let some = |n: u64, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let (free, tasks, start, held) = (n(&read["free"]), n(&read["tasks"]), n(&read["start"]), &read["held"]);
    let most = held["most"].as_u64().map(|most| format!("{} at most now", some(most, "helper")));
    let why = held.is_object().then(|| {
        let reason = match held["why"].as_str().unwrap_or("") {
            "empty" => "its account is empty",
            "walled" => "its account takes no more requests",
            "reserve" => "the rest of its account is kept back",
            "pace" => "its account must last until it refills",
            "past-pace" => "its account is used up faster than it should be",
            "rest" => "it rests",
            "machine" => "its helpers wait for a machine",
            "unreachable" => "it cannot be woken now",
            "fresh-start" => "it ends its work for a fresh start",
            _ => "its model takes no more at once",
        };
        let until = held["until"].as_f64().filter(|at| *at > now).map_or_else(String::new, |at| format!(" until {}", zone.day_clock(at as i64, zone.date_at(now as i64))));
        format!("{reason}{until}")
    });
    // Its helpers and its free places add up to its limit only without these.
    let parked = Some(n(&read["parked"])).filter(|n| *n > 0).map(|n| format!("{n} of its helpers only wait{} for a machine and take{} no place", if n == 1 { "s" } else { "" }, if n == 1 { "s" } else { "" }));
    let told = |parts: [Option<String>; 3]| parts.into_iter().flatten().collect::<Vec<_>>().join(", ");
    if free == 0 {
        return why.map(|why| Places { said: format!("{} held: {why}", some(n(&held["places"]), "place")), warn: false, more: told([None, most, parked]) });
    }
    let work = match (tasks, start) {
        (0, _) => "no task waiting".to_owned(),
        (1, 0) => "its waiting task cannot start yet".to_owned(),
        (_, 0) => format!("none of its {tasks} waiting tasks can start yet"),
        _ => format!("{} waiting", some(start, "task")),
    };
    Some(Places {
        said: format!("{} free{}, {work}", some(free, "place"), if why.is_some() { " now" } else { "" }),
        warn: read["idle"] == true && start > 0,
        more: told([why.map(|why| format!("{} more held: {why}", n(&held["places"]))), most, parked]),
    })
}

/// The helpers of one agent, and beside them the press that opens its limit's form on its own page (crate::owner_forms).
/// Without a sign-in the numbers stand alone.
pub(crate) fn helpers_cell(l: &Line<'_>, hand: Hand<'_>) -> String {
    if !hand.signed_in { return esc(&l.helpers); }
    let mut said = esc(&helpers_said(&l.helpers));
    if let Some(p) = &l.places {
        let comma = |s: &str| if s.is_empty() { "" } else { ", " };
        if !p.said.is_empty() { let _ = write!(said, r#"<span class="fp{}"><i>, </i>{}</span>"#, if p.warn { " warn" } else { "" }, esc(&p.said)); }
        let _ = write!(said, "{}{}", comma(&p.more), esc(&p.more));
    }
    if hand.door.is_none() { return said; }
    let seat = qenc(l.seat);
    format!(r##"{said} <a class="pill" href="?seat={seat}&amp;cap={seat}#form">Change</a>"##)
}

/// "no agent is working", "1 agent is working", "3 agents are working"; without a noun, "none is", "1 is", "3 are".
pub(crate) fn counted(n: usize, one: &str, many: &str, rest: &str) -> String {
    if n == 0 {
        return format!("{} is {rest}", if one.is_empty() { "none".into() } else { format!("no {one}") });
    }
    let (word, verb) = if n == 1 { (one, "is") } else { (many, "are") };
    let word = if word.is_empty() { String::new() } else { format!(" {word}") };
    format!("{n}{word} {verb} {rest}")
}

/// The agent's newest words cut to "cap" characters, and their age; or why there are none. "fresh" words are its own.
/// Cut to one line they read as [`one_line`] has them; whole, only words that are one line do.
pub(crate) fn words(said: &Value, face: &str, now: f64, cap: usize) -> (String, String, bool) {
    if let Some(text) = said.get("text").and_then(Value::as_str) {
        let age = said.get("at").and_then(Value::as_f64).map_or_else(|| "time not read".into(), |at| ago_words((now - at).max(0.0) as u64));
        let text = if cap < usize::MAX || !text.trim().contains('\n') { one_line(text, face) } else { text };
        let flat = if cap < usize::MAX { text.split_whitespace().collect::<Vec<_>>().join(" ") } else { text.to_owned() };
        let shown = match flat.char_indices().nth(cap) {
            Some((end, _)) => format!("{}…", flat[..end].trim_end()),
            None => flat,
        };
        return (shown, age, true);
    }
    let why = said.get("why").and_then(Value::as_str).unwrap_or("its words were not read");
    // An agent that has said nothing yet or lately is no fault to explain to him (crate::sensors::no_words).
    let why = if why.starts_with("it wrote no words") { "No words to show yet." } else if why.starts_with("unknown keeps no") { "no transcript to read" } else { why };
    (why.to_owned(), String::new(), false)
}

/// Whether the acts are pressed on this page. A page the route is not mounted beside links to the agent's own page instead.
fn in_place(hand: Hand<'_>) -> bool { hand.door.is_some_and(|d| d.starts_with('/')) }

/// The state word of an agent he started from the page, until its program gives its first sign.
pub(crate) const STARTING: &str = "Starting";

pub(crate) fn acts(seat: &str, state: &str, held: bool, hand: Hand<'_>) -> String {
    let mut out = String::new();
    if hand.can_dm {
        let _ = write!(out, r##"<a href="?seat={}#write">Message</a>"##, qenc(seat));
    }
    let is = |words: &[&str]| words.iter().any(|s| s.eq_ignore_ascii_case(state));
    // A start he pressed is under way: a second press has nothing to do.
    // One never started keeps no session, so Resume would refuse it: the page's reason names what starts it.
    if hand.door.is_none() || is(&[STARTING, fleetd_seats::state::RESTARTING, fleetd_seats::state::NOT_STARTED]) { return out; }
    // The words the seat rule gives a program that runs (fleetd_seats::state); a rest that stands over one reads Paused.
    let up = is(&["Working", "Listening", "Not listening", "Stuck", "Frozen", "Cut off", "Unattended"]);
    let mut act = |key: &str, word: &str| out.push_str(&self::act(seat, key, word, hand));
    // A seat on another computer: a press here can neither wake nor restart it. A rest is a record here and holds.
    let away = state == fleetd_seats::state::ELSEWHERE;
    match (up, held) {
        _ if away => if held { act("end-rest", "End rest") } else { act("rest", "Rest") },
        (false, _) => {
            act("resume", "Resume");
            // Whether it runs could not be told: the one that does not fit is refused, and says so.
            if !held && is(&["Unknown"]) { act("relaunch", "Relaunch"); }
        }
        (true, true) => act("end-rest", "End rest"),
        (true, false) => { act("rest", "Rest"); act("relaunch", "Relaunch"); }
    }
    out
}

/// One act's button where the page presses it, else a link to the agent's own page.
pub(crate) fn act(seat: &str, key: &str, word: &str, hand: Hand<'_>) -> String {
    if in_place(hand) {
        format!(r#"<button type="button" data-act="{key}" data-seat="{}">{word}</button>"#, esc(seat))
    } else {
        format!(r#"<a href="{}">{word}</a>"#, esc(&format!("/seats?seat={}&action={key}#act", qenc(seat))))
    }
}

/// The press that changes the model an agent runs, on its own page: `fleet seat model`, which asks here for the name.
fn model_act(seat: &str, model: &str, hand: Hand<'_>) -> String {
    if !in_place(hand) { return String::new(); }
    format!(r#"<button type="button" data-act="model" data-seat="{}" data-model="{}">Model</button>"#, esc(seat), esc(model))
}

/// What the owner does rarely to one agent, on its own page under everything else: rest it with a reason or an end, thank
/// it, give it another name, set it aside. `query` is what an old link to the door asked for, so its form comes filled in.
pub(crate) fn more(seat: &str, state: &str, held: bool, hand: Hand<'_>, query: &serde_json::Map<String, Value>) -> String {
    if !in_place(hand) { return String::new(); }
    let (asked, q) = (crate::pages_b2::qv(query, "action"), |k| esc(crate::pages_b2::qv(query, k)));
    let form = |route: &str, act: &str, fixed: Value| crate::press::form(route, &format!("{act}:{seat}"), &fixed);
    let seat_form = |act: &str| form("/api/owner/seat", act, serde_json::json!({"seat": seat, "action": act}));
    let end = crate::press::END;
    let gone = ["archived", "retired"].iter().any(|w| state.eq_ignore_ascii_case(w));
    let mut out = format!(r#"<details class="setup" id="act"{}><summary>More for {}</summary><div class="presses">"#, if asked.is_empty() { "" } else { " open" }, esc(seat));
    let _ = if held {
        write!(out, r#"{}<h3>Its rest</h3><p class="sub">Resume also ends its rest. This only ends the rest and starts no program.</p><button data-busy="Ending…">End its rest</button>{end}"#, seat_form("end-rest"))
    } else if gone {
        Ok(())
    } else {
        write!(
            out,
            r#"{}<h3>Rest it</h3><p class="sub">Its turn ends now, also in the middle of it. Messages of agents no longer wake it until the rest ends. If its program runs, it stays open and you can still talk to it.</p><label>Why<input name="because" value="{}" data-else="Rested from the console" placeholder="Optional"></label><label>Until<input name="until" value="{}" placeholder="30m, 2h or 1d. Empty: until you end it"></label><button data-busy="Resting…">Rest it</button>{end}"#,
            seat_form("rest"), q("because"), q("until"),
        )
    };
    let stickers: String = crate::settings::DEFAULT_MOOD_STICKERS.iter().map(|s| format!(r#"<button name="sticker" value="{s}" data-busy="Sending…">{s}</button>"#)).collect();
    let _ = write!(
        out,
        r#"{}<h3>Thank it</h3><p class="sub">It goes on its mood record and wakes nothing.</p><label>What for<input name="why" maxlength="200" placeholder="Optional"></label>{stickers}{end}"#,
        form("/api/owner/kudos", "kudos", serde_json::json!({"seat": seat})),
    );
    let _ = write!(
        out,
        r#"{}<h3 id="rename">Rename it</h3><p class="sub">One that runs goes on with its work. The old name keeps reaching it.</p><label>New name<input name="new" required autocapitalize="off" autocomplete="off"></label><button name="apply" value="false" data-as="json" data-busy="Looking…">Show what would move</button><button name="apply" value="true" data-as="json" data-busy="Renaming…">Rename it</button>{end}"#,
        form("/api/owner/seat/rename", "rename", serde_json::json!({"seat": seat})),
    );
    let _ = if state.eq_ignore_ascii_case("archived") {
        write!(out, r#"{}<h3>It is archived</h3><p class="sub">Bringing it back puts it on the lists again. It does not start it.</p><button data-busy="Saving…">Bring it back</button>{end}"#, seat_form("unarchive"))
    } else {
        write!(out, r#"{}<h3>Archive it</h3><p class="sub">It leaves the lists. Its session and settings stay, and it can be brought back.</p><label>Why<input name="because" data-else="Archived from the console" placeholder="Optional"></label><button class="risky" data-busy="Archiving…">Archive it</button>{end}"#, seat_form("archive"))
    };
    out.push_str("</div></details>");
    out
}

/// The state word, with the computer a seat on another computer runs on and when it was last heard from.
fn state_words(l: &Line<'_>) -> String {
    if !l.rest.is_empty() { return l.rest.clone(); }
    // The word its row says; one on another computer says its note beside it instead.
    let word = if l.state == fleetd_seats::state::ELSEWHERE { crate::pages_people_trace::state_shown(l.state, l.record) } else { l.word };
    // The reason names the computer; one who is not signed in reads no reason, and the name alone.
    let on = l.record["machine"].as_str().filter(|on| !on.is_empty() && !l.heard.contains(on)).map_or_else(String::new, |on| format!("runs on {on}"));
    let more = [on, l.heard.clone()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("; ");
    if more.is_empty() { esc(word) } else { format!("{} <small>{}</small>", esc(word), esc(&more)) }
}

fn lane_row(row: &str) -> (&str, &str) {
    let parts = row.strip_prefix('[').and_then(|r| r.split_once("Z ")).filter(|(head, _)| head.split_whitespace().count() == 3)
        .and_then(|(_, rest)| rest.split_once(": ")).and_then(|(who, text)| Some((who.split_whitespace().next()?, text)));
    parts.unwrap_or(("", row))
}

/// The box he writes to one agent in, on its own page, on its card of the Team tab and in its opened row on Home: one a page
/// (assets/console_box.js, which keeps his words under the lane's name, where Chat keeps them).
pub(crate) fn write_box(seat: &str, hand: Hand<'_>) -> String {
    format!(
        r#"<form id="write" data-write="dm" data-seat="{0}" data-lane="{2}"><textarea name="text" rows="3" placeholder="Write to {0}" aria-label="Write to {0}"></textarea><button type="button" class="button" data-act="dm">Send</button>{1} <span id="said" role="status"></span></form>"#,
        esc(seat), if hand.can_picture { PICTURE } else { "" }, qenc(&fleetd_chat::store::dm_room(seat)),
    )
}

/// "Its window", folded (crate::window_view): only an opened part reads. One that runs elsewhere or not at all has none,
/// and says so.
fn window_part(seat: &str, state: &str) -> String {
    use fleetd_seats::state as s;
    let none = |why: &str| format!(r#"<p class="sub window">Its window: {why}</p>"#);
    if state == s::ELSEWHERE { return none("it runs on another computer, so it cannot be shown here."); }
    if [s::ASLEEP, s::SAVED_ONLY, s::CRASHED, s::GONE, s::NOT_STARTED, s::PARKED, s::ARCHIVED, s::RETIRED].iter().any(|w| state.eq_ignore_ascii_case(w)) {
        return none("it is not running, so there is none.");
    }
    format!(
        r#"<details class="setup window" data-window="{}" ontoggle="import('/console_window.js').then(m=>m.open(this))"><summary>Its window</summary><p id="window" class="sub" role="status">Reading…</p><pre tabindex="0" hidden></pre>{WINDOW_PRESS}</details>"#,
        esc(seat),
    )
}

/// Where the keys and the line of [`window_press`] go, under the screen.
pub(crate) const WINDOW_PRESS: &str = "<!--window-press-->";

/// The line and the keys under an agent's window (crate::decisions::PANE_PRESS; assets/console_window.js sends them). The
/// keys are those of `fleet seat key`, from its own list. Nothing is pressed before a screen with its mark stands.
pub(crate) fn window_press(seat: &str) -> String {
    const FIRST: [&str; 5] = ["enter", "up", "down", "esc", "esc-esc"];
    let mut names: Vec<&str> = fleetd_seats::host::keys::KEYS.iter().map(|(name, _)| *name).collect();
    names.sort_by_key(|name| FIRST.iter().position(|first| first == name).unwrap_or(FIRST.len()));
    let keys: String = names.iter().map(|name| {
        let word = fleetd_seats::host::keys::word(name);
        let note = if *name == "esc" { " <small>stops what it does</small>" } else { "" };
        format!(r#"<button type="button" data-key="{name}" disabled>{word}{note}</button>"#)
    }).collect();
    format!(
        r#"<form class="press" data-write="window:{0}"><label>Type into this window<input name="line" autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck="false" enterkeyhint="send"></label><button data-busy="Sending…" disabled>Send</button><div class="keys">{keys}</div><output role="status"></output><p class="sub">This goes into the window itself, as if typed at it. To give it a message, use “Write to {0}” below.</p></form>"#,
        esc(seat),
    )
}

fn web_part(seat: &str, state: &str) -> String {
    if state == fleetd_seats::state::ELSEWHERE { return r#"<p class="sub webpage">Its web page: it runs on another computer, so it cannot be shown here.</p>"#.into(); }
    format!(r#"<details class="setup webpage" style="grid-column:1/-1;min-width:0;margin:0 0 6px" data-agent="{}" ontoggle="import('/console_agent_page.js').then(m=>m.open(this))"><summary>Show the page</summary><p id="page" class="sub" role="status">Looking…</p></details>"#, esc(seat))
}

/// One agent's page: `about`, which its opened row shows too, its last words whole, its work, his lane with it and the box to
/// answer in; "setup" stays folded.
pub(crate) fn pane(l: &Line<'_>, about: &str, work: &str, lane: &Value, setup: &str, now: f64, hand: Hand<'_>) -> String {
    // Its room posts stand in for words no page can read (crate::sensors own_posts).
    let posts = l.said["posts"].as_array().filter(|_| hand.signed_in).map_or(&[][..], Vec::as_slice);
    let (said, age, own) = if hand.signed_in { words(l.said, l.face, now, usize::MAX) } else { ("Hidden until you sign in.".into(), String::new(), false) };
    let face = if l.face.is_empty() { String::new() } else { format!("<i>{}</i> ", esc(l.face)) };
    let state = match &l.stuck {
        Some(why) => format!(r#"<b class="bad">{}</b>"#, esc(&crate::pages_people_trace::stuck_said(l.word, why))),
        None => state_words(l),
    };
    // Stop stands under Rest and Resume, on its own page alone: an opened row takes "about". As those two, it is not offered
    // for one that was never started or is on another computer.
    let stops = hand.press && !crate::pages_people_trace::is_left_out(l.state) && ![fleetd_seats::state::ELSEWHERE, fleetd_seats::state::NOT_STARTED].contains(&l.state);
    let window = if hand.signed_in { window_part(l.seat, l.state) + &web_part(l.seat, l.state) } else { String::new() };
    let mut out = format!(
        r#"<div class="pane" data-seat="{}"><div class="ph"><h2>{face}{} <small>{state} {} · last turn {}</small></h2><span class="ag-act">{}</span></div>{about}<div class="pg">{window}<div>{}<h3>{}{}</h3>"#,
        esc(l.seat), esc(l.seat), if l.model.is_empty() { String::new() } else { format!(" · {}", esc(l.model)) }, esc(&l.last), if l.state == fleetd_seats::state::ELSEWHERE { String::new() } else { model_act(l.seat, l.model, hand) },
        if stops { crate::stop_press::HERE } else { "" },
        if posts.is_empty() { "Last words" } else { "What it last posted" }, if age.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&age)) },
    );
    if posts.is_empty() {
        let _ = write!(out, r#"<div class="words{}">{}</div>"#, if own { "" } else { " none" }, esc(&said));
    }
    for post in posts {
        let (text, age, _) = words(post, l.face, now, usize::MAX);
        let cut = if post["cut"] == true { " Cut here; the rest is in the room." } else { "" };
        let _ = write!(out, r#"<p class="sub">{}, {} ago{cut}</p><div class="words">{}</div>"#, esc(post["room"].as_str().unwrap_or("")), esc(&age), esc(&text));
    }
    if l.said.get("cut").and_then(Value::as_bool) == Some(true) {
        out.push_str(r#"<p class="sub">Cut here; the rest is in its transcript.</p>"#);
    }
    // An agent set aside reads nothing, so it gets no box.
    let gone = ["archived", "retired"].into_iter().find(|w| l.state.eq_ignore_ascii_case(w));
    if let Some(word) = gone {
        let _ = write!(out, r#"<p class="sub">{} is {word}; nobody reads messages to it.</p>"#, esc(l.seat));
    } else if hand.can_dm {
        out.push_str(&write_box(l.seat, hand));
    }
    let _ = write!(out, "</div><div><h3>Work</h3>{work}");
    if hand.can_dm {
        let rows = lane.get("lines").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let not_read = lane.get("not_read").and_then(Value::as_bool) == Some(true);
        // A lane nobody has written in has no page yet, so it gets no link.
        let whole = if rows.is_empty() && !not_read { String::new() } else { format!(r#" <small><a class="lone" href="/chat/{}">open it</a></small>"#, qenc(&fleetd_chat::store::dm_room(l.seat))) };
        let _ = write!(out, "<h3>Your chat with it{whole}</h3>");
        let owners: Vec<String> = lane["owner_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        // A service's own line to the agent is no part of his talk with it; Chat folds it away (needs_act::sender_is_machine).
        let said: Vec<(usize, &str)> = rows.iter().filter_map(Value::as_str).enumerate().filter(|(_, row)| !fleetd_chat::store::is_machine(lane_row(row).0)).collect();
        for &(i, row) in &said {
            let at = lane.get("ts").and_then(|t| t.get(i)).and_then(crate::roster::epoch_secs);
            let age = at.map_or_else(String::new, |at| format!(" <small>{} ago</small>", ago_words((now - at).max(0.0) as u64)));
            // A row the console wrote after his press reads as Chat reads it, without a name.
            let note = crate::chat::split_line(row).and_then(|(_, _, who, text)| crate::chat::console_note(who, text, &owners));
            let (who, text) = note.as_deref().map_or_else(|| lane_row(row), |note| ("", note));
            let _ = write!(out, r#"<p class="lane"><b>{}</b> {}{age}</p>"#, esc(who), esc(text));
        }
        if said.is_empty() {
            let empty = if lane.get("not_read").and_then(Value::as_bool) == Some(true) { "The chat could not be read." } else { "Nothing written in it yet." };
            let why = lane.get("why").and_then(Value::as_str).unwrap_or(empty);
            let _ = write!(out, r#"<p class="sub">{}</p>"#, esc(why));
        }
    }
    let _ = write!(out, r#"</div></div><details class="setup"><summary>Setup and processes</summary>{setup}</details></div>"#);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each state has the acts that fit it, pressed on the page the route is mounted beside; elsewhere they open the agent's page.
    #[test]
    fn acts_are_buttons_where_the_route_is_mounted_and_links_elsewhere() {
        let at = |door: Option<&'static str>, state: &str, held: bool| acts("seat-a", state, held, Hand { door, can_dm: true, can_picture: true, signed_in: true, missing: None, press: false });
        let here = at(Some("/owner/"), "Asleep", false);
        assert!(here.contains(r#"<button type="button" data-act="resume" data-seat="seat-a">Resume</button>"#), "{here}");
        assert_eq!(here.matches("data-act").count(), 1, "one that is down is woken, nothing else: {here}");
        assert_eq!(at(Some("/owner/"), "Resting", true), here, "a rest is no second button: waking ends it");
        let up = at(Some("/owner/"), "Working", false);
        assert!(up.contains(r#"data-act="rest""#) && up.contains(r#"data-act="relaunch""#) && !up.contains("resume"), "{up}");
        // A program that runs is refused a wake ("already running. Relaunch restarts it"), so its row must offer that restart.
        for state in ["Not listening", "Stuck", "Frozen", "Cut off", "Unattended"] {
            assert_eq!(at(Some("/owner/"), state, false), up, "{state}: its program runs");
        }
        assert!(!at(Some("/owner/"), STARTING, false).contains("data-act"), "one he just started has no press");
        let unread = at(Some("/owner/"), "Unknown", false);
        assert!(unread.contains(r#"data-act="resume""#) && unread.contains(r#"data-act="relaunch""#), "whether it runs is not known, so both: {unread}");
        let away = at(Some("http://127.0.0.1:1/"), "Working", true);
        assert!(away.contains(r#"href="/seats?seat=seat-a&amp;action=end-rest#act""#) && !away.contains("data-act") && !away.contains("127.0.0.1"), "{away}");
        assert_eq!(at(None, "Working", false).matches("<a ").count(), 1, "no door, no act: only Message");
        let away = at(Some("/owner/"), fleetd_seats::state::ELSEWHERE, false);
        assert!(!away.contains("resume") && !away.contains("relaunch"), "neither reaches it from here: {away}");
    }

    /// The model is changed by one press on the agent's page, and only where he may act.
    #[test]
    fn the_model_press_names_the_agent_and_the_model_it_runs() {
        let hand = |door: Option<&'static str>| Hand { door, can_dm: true, can_picture: true, signed_in: true, missing: None, press: false };
        assert_eq!(model_act("seat-a", "m-1", hand(Some("/owner/"))), r#"<button type="button" data-act="model" data-seat="seat-a" data-model="m-1">Model</button>"#);
        assert_eq!(model_act("seat-a", "m-1", hand(Some("http://127.0.0.1:1/"))), "");
        assert_eq!(model_act("seat-a", "m-1", hand(None)), "");
    }

    #[test]
    fn a_lane_row_names_its_writer_and_an_unknown_shape_is_shown_whole() {
        assert_eq!(lane_row("[1] 80ed56fe 08:09Z seat-a -> @you (dm): done (dm): twice"), ("seat-a", "done (dm): twice"));
        assert_eq!(lane_row("[2] 0c57e57c 14:10Z owner: Order: which one?"), ("owner", "Order: which one?"));
        assert_eq!(lane_row("the lane did not read"), ("", "the lane did not read"));
    }

    #[test]
    fn words_are_cut_on_a_character_and_a_missing_value_gives_its_reason() {
        let said = serde_json::json!({"text": "\u{00e9}t\u{00e9}  \n fini", "at": 100.0});
        assert_eq!(words(&said, "", 160.0, 5), ("\u{00e9}t\u{00e9} f…".into(), "1m".into(), true));
        assert_eq!(words(&serde_json::json!({"why": "sealed"}), "", 0.0, 5), ("sealed".into(), String::new(), false));
        assert_eq!(words(&Value::Null, "", 0.0, 5).0, "its words were not read");
    }

    #[test]
    fn an_unreadable_lane_is_never_drawn_as_empty() {
        let line = Line {
            seat: "seat-a", face: "", state: "Working", word: "Burning", record: &Value::Null, stuck: None, heard: String::new(), rest: String::new(), doing: (String::new(), false),
            said: &Value::Null, helpers: "0".into(), places: None, model: "", last: "1m".into(),
        };
        let unread = serde_json::json!({"name": "dm-seat-a", "not_read": true, "lines": []});
        let html = pane(&line, "", "", &unread, "", 100.0, Hand { door: None, can_dm: true, can_picture: false, signed_in: true, missing: None, press: false });
        assert!(html.contains("The chat could not be read."), "{html}");
        assert!(!html.contains("Nothing written in it yet."), "{html}");
    }
}
