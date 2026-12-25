
use crate::pages_b2::qenc;
use crate::sensors::one_line;
use crate::render::{ago_words, esc};
use serde_json::Value;
use std::fmt::Write as _;

/// Who the page is drawn for: whether its acts are his to press ([`in_place`]), and whether he may write a message.
#[derive(Clone, Copy)]
pub(crate) struct Hand<'a> {
    pub door: Option<&'a str>,
    pub can_dm: bool,
    /// Whether the message may carry a picture.
    pub can_picture: bool,
    /// Whether he is signed in, or looks through a window he approved: only then are words and tasks drawn.
    pub signed_in: bool,
    /// Which buttons a signed-in reader lacks here, why, and what to do.
    pub missing: Option<&'a str>,
}

/// The button that adds a picture to the message beside it (assets/console_box.js): on a phone it opens the camera roll.
pub(crate) const PICTURE: &str = r#" <button type="button" class="button" data-picture onclick="import('/console_box.js').then(m=>m.pick())">Picture</button>"#;

/// One agent as the Now tab and its own page show it.
pub(crate) struct Line<'a> {
    pub seat: &'a str,
    pub face: &'a str,
    pub state: &'a str,
    /// Why it needs him, when it does.
    pub stuck: Option<String>,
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
    pub held: bool,
    /// Its mood icon's cell, the row's first column.
    pub mood: String,
}

/// An agent's helpers in words, as the signed-in reader has them: "5 of 8 helpers", "1 helper", "helpers not read".
fn helpers_said(numbers: &str) -> String {
    if numbers == "not read" { return "helpers not read".into(); }
    if let Some((run, limit)) = numbers.split_once(", limit ") { return format!("{run} helpers, limit {limit}"); }
    format!("{numbers} helper{}", if numbers == "1" || numbers.ends_with("of 1") { "" } else { "s" })
}

/// Why an agent's helper places stand free, in words.
pub(crate) struct Places {
    /// The clause beside its helpers; empty where it did not read.
    pub said: String,
    /// Tasks wait, and the board asks it for more helpers.
    pub warn: bool,
    /// What only its own page adds: the places held back beside those free now, or what did not read.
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

/// The helpers of one agent, and beside them the press that opens its limit's form on this page (crate::owner_forms).
/// `own`: the page is that agent's own. Without a sign-in the numbers stand alone.
fn helpers_cell(l: &Line<'_>, own: bool, hand: Hand<'_>) -> String {
    if !hand.signed_in { return esc(&l.helpers); }
    let mut said = esc(&helpers_said(&l.helpers));
    if let Some(p) = &l.places {
        let comma = |s: &str| if s.is_empty() { "" } else { ", " };
        if !p.said.is_empty() { let _ = write!(said, r#"<span class="fp{}"><i>, </i>{}</span>"#, if p.warn { " warn" } else { "" }, esc(&p.said)); }
        if own { let _ = write!(said, "{}{}", comma(&p.more), esc(&p.more)); }
    }
    if hand.door.is_none() { return said; }
    let seat = qenc(l.seat);
    let page = if own { format!("seat={seat}&amp;") } else { String::new() };
    format!(r##"{said} <a class="pill" href="?{page}cap={seat}#form">Change</a>"##)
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
    (said.get("why").and_then(Value::as_str).unwrap_or("its words were not read").to_owned(), String::new(), false)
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
    if hand.door.is_none() || is(&[STARTING]) { return out; }
    // The words the seat rule gives a program that runs (fleetd_seats::state); a rest that stands over one reads Paused.
    let up = is(&["Working", "Listening", "Not listening", "Stuck", "Frozen", "Cut off", "Unattended"]);
    let mut act = |key: &str, word: &str| {
        let _ = if in_place(hand) {
            write!(out, r#"<button type="button" data-act="{key}" data-seat="{}">{word}</button>"#, esc(seat))
        } else {
            write!(out, r#"<a href="{}">{word}</a>"#, esc(&format!("/seats?seat={}&action={key}#act", qenc(seat))))
        };
    };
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
    let mut out = format!(r#"<details class="setup" id="act"{}><summary>More for {}</summary><div class="presses">"#, if asked.is_empty() { "" } else { " open" }, esc(seat));
    let _ = if held {
        write!(out, r#"{}<h3>Its rest</h3><p class="sub">Resume also ends its rest. This only ends the rest and starts no program.</p><button data-busy="Ending…">End its rest</button>{end}"#, seat_form("end-rest"))
    } else {
        write!(
            out,
            r#"{}<h3>Rest it</h3><p class="sub">Its turn ends now, also in the middle of it. Its program stays open, and nothing wakes it until the rest ends.</p><label>Why<input name="because" value="{}" data-else="Rested from the console" placeholder="Optional"></label><label>Until<input name="until" value="{}" placeholder="30m, 2h or 1d. Empty: until you end it"></label><button data-busy="Resting…">Rest it</button>{end}"#,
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

/// The Now tab's rows under their column names. Without a sign-in the two columns of words are left out.
pub(crate) fn now_rows(lines: &[Line<'_>], now: f64, hand: Hand<'_>) -> String {
    let (plain, told) = if hand.signed_in { ("", "<span>Doing now</span><span>Last words</span>") } else { (" plain", "") };
    let mut out = format!(r#"<div class="now{plain}"><div class="nowh"><span title="Mood"></span><span>Agent</span><span>State</span>{told}<span class="hp">Helpers</span><span>Last turn</span><span></span></div>"#);
    for l in lines {
        let (said, age, own) = words(l.said, l.face, now, 260);
        let href = format!("?seat={}", qenc(l.seat));
        let face = if l.face.is_empty() { String::new() } else { format!("<i>{}</i> ", esc(l.face)) };
        // Why it is stuck comes before the work it holds up.
        let (state, doing, named) = match &l.stuck {
            Some(why) if !hand.signed_in => (format!(r#"<b class="bad">Stuck: {}</b>"#, esc(why)), String::new(), true),
            Some(why) => (r#"<b class="bad">Stuck</b>"#.to_owned(), format!(r#"<b class="bad">{}</b> {}"#, esc(why), l.doing.0), true),
            None => (state_words(l), l.doing.0.clone(), l.doing.1),
        };
        let told = if hand.signed_in {
            format!(
                r#"<span class="do{}">{doing}</span><a class="wd{}" href="{href}">{}{}</a>"#,
                if named { "" } else { " none" },
                if own { "" } else { " none" },
                esc(&said),
                if age.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&age)) },
            )
        } else { String::new() };
        let _ = write!(
            out,
            r#"<div class="nr{}" data-seat="{}">{}<a class="n" href="{href}">{face}<b>{}</b></a><span class="st">{state}</span>{told}<span class="hp">{}</span><span class="lt">{}</span><span class="ag-act">{}</span></div>"#,
            if l.stuck.is_some() { " stuck" } else if l.state.eq_ignore_ascii_case("working") { "" } else { " idle" },
            esc(l.seat),
            l.mood,
            esc(l.seat),
            helpers_cell(l, false, hand),
            esc(l.last.trim_end_matches(" ago")),
            acts(l.seat, l.state, l.held, hand),
        );
    }
    out.push_str("</div>");
    out
}

/// The state word, with the computer a seat on another computer runs on and when it was last heard from.
fn state_words(l: &Line<'_>) -> String {
    if !l.rest.is_empty() { return l.rest.clone(); }
    if l.heard.is_empty() { return esc(l.state); }
    format!("{} <small>{}</small>", esc(l.state), esc(&l.heard))
}

/// A line that sums up agents the tab does not list, with a link to them.
pub(crate) fn folded(n: usize, words: &str, href: &str, note: &str) -> String {
    format!(r#"<a href="{}">{n} {}</a> <small>{}</small>"#, esc(href), esc(words), esc(note))
}

fn lane_row(row: &str) -> (&str, &str) {
    let parts = row.split_once(" (dm): ").and_then(|(head, text)| Some((head.split_whitespace().nth(3)?, text)));
    parts.unwrap_or(("", row))
}

/// One agent's page: its last words whole, its work, his lane with it and the box to answer in; "setup" stays folded.
pub(crate) fn pane(l: &Line<'_>, work: &str, lane: &Value, setup: &str, now: f64, hand: Hand<'_>) -> String {
    let (said, age, own) = if hand.signed_in { words(l.said, l.face, now, usize::MAX) } else { ("Hidden until you sign in.".into(), String::new(), false) };
    let face = if l.face.is_empty() { String::new() } else { format!("<i>{}</i> ", esc(l.face)) };
    let state = match &l.stuck {
        Some(why) => format!(r#"<b class="bad">Stuck: {}</b>"#, esc(why)),
        None => state_words(l),
    };
    let mut out = format!(
        r#"<div class="pane" data-seat="{}"><div class="ph"><h2>{face}{} <small>{state} {} · last turn {} · {}{}</small></h2><span class="ag-act">{}{}</span></div><div class="pg"><div><h3>Last words{}</h3>"#,
        esc(l.seat), esc(l.seat), if l.model.is_empty() { String::new() } else { format!(" · {}", esc(l.model)) }, esc(&l.last), if hand.signed_in { "" } else { "helpers " }, helpers_cell(l, true, hand),
        // Its box is on this page, so no Message link here.
        acts(l.seat, l.state, l.held, Hand { can_dm: false, ..hand }), if l.state == fleetd_seats::state::ELSEWHERE { String::new() } else { model_act(l.seat, l.model, hand) },
        if age.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&age)) },
    );
    let _ = write!(out, r#"<div class="words{}">{}</div>"#, if own { "" } else { " none" }, esc(&said));
    if l.said.get("cut").and_then(Value::as_bool) == Some(true) {
        out.push_str(r#"<p class="sub">Cut here; the rest is in its transcript.</p>"#);
    }
    if hand.can_dm {
        let _ = write!(
            out,
            r#"<form id="write" data-write="dm" data-seat="{}"><textarea name="text" rows="3" placeholder="Write to {}" aria-label="Write to {}"></textarea><button type="button" class="button" data-act="dm">Send</button>{} <span id="said" role="status"></span></form>"#,
            esc(l.seat), esc(l.seat), esc(l.seat), if hand.can_picture { PICTURE } else { "" },
        );
    }
    let _ = write!(out, "</div><div><h3>Work</h3>{work}");
    if hand.can_dm {
        let rows = lane.get("lines").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let not_read = lane.get("not_read").and_then(Value::as_bool) == Some(true);
        // A lane nobody has written in has no page yet, so it gets no link.
        let whole = if rows.is_empty() && !not_read { String::new() } else { format!(r#" <small><a href="/chat/{}">open it</a></small>"#, qenc(&fleetd_chat::store::dm_room(l.seat))) };
        let _ = write!(out, "<h3>Your lane{whole}</h3>");
        for (i, row) in rows.iter().filter_map(Value::as_str).enumerate() {
            let at = lane.get("ts").and_then(|t| t.get(i)).and_then(crate::roster::epoch_secs);
            let age = at.map_or_else(String::new, |at| format!(" <small>{} ago</small>", ago_words((now - at).max(0.0) as u64)));
            let (who, text) = lane_row(row);
            let _ = write!(out, r#"<p class="lane"><b>{}</b> {}{age}</p>"#, esc(who), esc(text));
        }
        if rows.is_empty() {
            let empty = if lane.get("not_read").and_then(Value::as_bool) == Some(true) { "The lane could not be read." } else { "Nothing written in it yet." };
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
        let at = |door: Option<&'static str>, state: &str, held: bool| acts("seat-a", state, held, Hand { door, can_dm: true, can_picture: true, signed_in: true, missing: None });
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
        let hand = |door: Option<&'static str>| Hand { door, can_dm: true, can_picture: true, signed_in: true, missing: None };
        assert_eq!(model_act("seat-a", "m-1", hand(Some("/owner/"))), r#"<button type="button" data-act="model" data-seat="seat-a" data-model="m-1">Model</button>"#);
        assert_eq!(model_act("seat-a", "m-1", hand(Some("http://127.0.0.1:1/"))), "");
        assert_eq!(model_act("seat-a", "m-1", hand(None)), "");
    }

    #[test]
    fn a_lane_row_names_its_writer_and_an_unknown_shape_is_shown_whole() {
        assert_eq!(lane_row("[1] 80ed56fe 08:09Z seat-a -> @you (dm): done (dm): twice"), ("seat-a", "done (dm): twice"));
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
            seat: "seat-a", face: "", state: "Working", stuck: None, heard: String::new(), rest: String::new(), doing: (String::new(), false),
            said: &Value::Null, helpers: "0".into(), places: None, model: "", last: "1m".into(), held: false, mood: String::new(),
        };
        let unread = serde_json::json!({"name": "dm-seat-a", "not_read": true, "lines": []});
        let html = pane(&line, "", &unread, "", 100.0, Hand { door: None, can_dm: true, can_picture: false, signed_in: true, missing: None });
        assert!(html.contains("The lane could not be read."), "{html}");
        assert!(!html.contains("Nothing written in it yet."), "{html}");
    }
}
